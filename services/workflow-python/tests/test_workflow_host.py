from __future__ import annotations

import asyncio
import contextlib
import importlib.util
import json
import os
import select
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import types
import unittest
import urllib.error
import urllib.request
from collections.abc import Iterator
from pathlib import Path
from unittest.mock import patch


def load_workflow_host():
    module_path = Path(__file__).resolve().parents[1] / "workflow_host.py"
    sys.path.insert(0, str(module_path.parent))
    spec = importlib.util.spec_from_file_location("workflow_host_under_test", module_path)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class FakePool:
    def __init__(self) -> None:
        self.closed = False

    async def close(self) -> None:
        self.closed = True


class FakeRpc:
    def __init__(self) -> None:
        self.drained = False

    async def drain_notifications(self) -> None:
        self.drained = True


class RequestRpc(FakeRpc):
    def __init__(self) -> None:
        super().__init__()
        self.requests = []

    async def request(self, payload):
        self.requests.append(payload)
        message_type = payload["type"]
        if message_type == "ctx.step.get":
            return {"done": False, "checkpoint_name": "checkpoint-1"}
        if message_type == "ctx.step.put":
            return payload["value"]
        if message_type == "ctx.call_tool":
            return {
                "tool": payload["tool"],
                "method": payload["method"],
                "args": payload["args"],
                "via": "rpc",
            }
        if message_type == "ctx.agent_turn":
            return payload["args"]
        if message_type == "ctx.run_agents":
            return {
                "results": [
                    {
                        "index": index,
                        "name": agent["name"],
                        "ok": True,
                        "result": agent,
                    }
                    for index, agent in enumerate(payload["agents"])
                ],
                "succeeded": len(payload["agents"]),
                "failed": 0,
            }
        if message_type == "ctx.workflow.start":
            return {
                "workflow_name": payload["workflow_name"],
                "task_id": "task-child",
                "run_id": "run-child",
                "created": True,
            }
        if message_type == "ctx.post_to_slack":
            return {"channel": payload["channel"], "ts": "1710000000.000100"}
        if message_type == "ctx.update_slack":
            return {"ok": True, "channel": payload["message"]["channel"], "ts": payload["message"]["ts"]}
        if message_type == "ctx.sleep":
            return {"slept": True}
        if message_type == "ctx.event.wait":
            return {"approved": True}
        raise AssertionError(f"unexpected request {payload}")


class WorkflowHostTests(unittest.TestCase):
    @contextlib.contextmanager
    def workflow_host(
        self,
        source: str | None = None,
        *,
        filename: str = "workflow.py",
    ) -> Iterator[subprocess.Popen[str]]:
        host_path = Path(__file__).resolve().parents[1] / "workflow_host.py"
        with tempfile.TemporaryDirectory() as tmp:
            if source is not None:
                (Path(tmp) / filename).write_text(source)
            proc = subprocess.Popen(
                [sys.executable, str(host_path)],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env={**os.environ, "WORKFLOW_DIRS": tmp},
            )
            assert proc.stdin is not None
            assert proc.stdout is not None
            assert proc.stderr is not None
            try:
                yield proc
            finally:
                self.stop_host(proc)

    def send_host_message(
        self,
        proc: subprocess.Popen[str],
        message: dict,
    ) -> None:
        assert proc.stdin is not None
        proc.stdin.write(json.dumps(message) + "\n")
        proc.stdin.flush()

    def read_host_message(
        self,
        proc: subprocess.Popen[str],
        *,
        timeout: float = 2,
    ) -> dict:
        assert proc.stdout is not None
        readable, _, _ = select.select([proc.stdout], [], [], timeout)
        self.assertTrue(readable, "workflow host did not emit a response")
        line = proc.stdout.readline()
        self.assertTrue(line, "workflow host closed stdout before emitting a response")
        return json.loads(line)

    def stop_host(self, proc: subprocess.Popen[str]) -> None:
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=2)
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None and not stream.closed:
                stream.close()

    def test_workflow_api_modules_are_importable(self) -> None:
        load_workflow_host()

        from api.runtime_control import ControlPlaneError, canonical_json, decode_jsonb
        from api.workflow_engine import Delivery, WorkflowContext

        self.assertEqual(canonical_json({"b": 1, "a": 2}), '{"a":2,"b":1}')
        self.assertEqual(decode_jsonb('{"ok": true}', {}), {"ok": True})
        self.assertEqual(Delivery().metadata, {})
        self.assertTrue(WorkflowContext)

        error = ControlPlaneError("INVALID", "bad input", 422)
        self.assertEqual(error.to_dict()["status_code"], 422)
        self.assertIn("INVALID", str(error))

    def test_step_accepts_step_kind_and_binds_tool_manager_rpc(self) -> None:
        host = load_workflow_host()
        from api import app as workflow_app

        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        async def run_step():
            async def call_tool():
                manager = workflow_app.get_tool_manager()
                return await manager.call_tool_raw("demo", "method", {"x": 1})

            return await ctx.step("call_tool", call_tool, step_kind="tool_call")

        with patch.object(workflow_app, "resolve_tool_shim", return_value=None):
            result = asyncio.run(run_step())

        self.assertEqual(result["via"], "rpc")
        self.assertEqual(rpc.requests[0]["type"], "ctx.step.get")
        self.assertEqual(rpc.requests[0]["step_kind"], "tool_call")
        self.assertEqual(rpc.requests[-1]["type"], "ctx.step.put")
        self.assertEqual(rpc.requests[-1]["step_kind"], "tool_call")

    def test_sleep_sends_duration_seconds(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        asyncio.run(ctx.sleep("pause", 2.5))

        self.assertEqual(
            rpc.requests,
            [{"type": "ctx.sleep", "step": "pause", "duration_seconds": 2.5}],
        )

    def test_wait_for_event_sends_durable_event_identity_and_timeout(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        result = asyncio.run(
            ctx.wait_for_event("approval", "review", "change:42", timeout=30)
        )

        self.assertEqual(result, {"approved": True})
        self.assertEqual(
            rpc.requests,
            [
                {
                    "type": "ctx.event.wait",
                    "step": "approval",
                    "event_type": "review",
                    "correlation_id": "change:42",
                    "timeout_seconds": 30.0,
                }
            ],
        )

    def test_tools_proxy_calls_tool_manager(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        async def call_tool():
            return await ctx.tools.demo.method(x=1)

        from api import app as workflow_app

        with patch.object(workflow_app, "resolve_tool_shim", return_value=None):
            result = asyncio.run(call_tool())

        self.assertEqual(
            result,
            {"tool": "demo", "method": "method", "args": {"x": 1}, "via": "rpc"},
        )

    def test_run_agent_accepts_positional_step_name_with_text(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        result = asyncio.run(ctx.run_agent("draft_summary", text="summarize this"))

        self.assertEqual(result, {"name": "draft_summary", "text": "summarize this"})

    def test_agent_turn_applies_workflow_agent_defaults(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
            agent_defaults={"model": "claude-opus-4-8", "reasoning": "high"},
        )

        result = asyncio.run(ctx.agent_turn("do the thing"))

        self.assertEqual(
            result,
            {"model": "claude-opus-4-8", "reasoning": "high", "text": "do the thing"},
        )

    def test_agent_turn_per_call_kwargs_override_agent_defaults(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
            agent_defaults={"model": "claude-opus-4-8", "reasoning": "high"},
        )

        result = asyncio.run(ctx.agent_turn("cheap step", reasoning="low"))

        self.assertEqual(
            result,
            {"model": "claude-opus-4-8", "reasoning": "low", "text": "cheap step"},
        )

    def test_agent_turn_forwards_principal_foreign_id(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        result = asyncio.run(
            ctx.agent_turn("do the thing", principal="finance-automation")
        )

        self.assertEqual(
            result,
            {"principal": "finance-automation", "text": "do the thing"},
        )

    def test_run_agents_applies_defaults_and_preserves_input_order(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
            agent_defaults={"harness": "codex", "reasoning": "high"},
        )

        result = asyncio.run(
            ctx.run_agents(
                [
                    {"name": "correctness", "text": "Review correctness"},
                    {
                        "name": "security",
                        "text": "Review security",
                        "reasoning": "medium",
                    },
                ],
                max_concurrency=2,
            )
        )

        self.assertEqual(rpc.requests[-1]["type"], "ctx.run_agents")
        self.assertEqual(rpc.requests[-1]["max_concurrency"], 2)
        self.assertEqual(
            rpc.requests[-1]["agents"],
            [
                {
                    "harness": "codex",
                    "reasoning": "high",
                    "name": "correctness",
                    "text": "Review correctness",
                },
                {
                    "harness": "codex",
                    "reasoning": "medium",
                    "name": "security",
                    "text": "Review security",
                },
            ],
        )
        self.assertEqual(
            [item["name"] for item in result["results"]],
            ["correctness", "security"],
        )

    def test_run_agents_rejects_non_mapping_items_before_rpc(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        with self.assertRaisesRegex(TypeError, "agent at index 1 must be a dict"):
            asyncio.run(
                ctx.run_agents(
                    [
                        {"name": "correctness", "text": "Review correctness"},
                        "not-an-agent",  # type: ignore[list-item]
                    ]
                )
            )

        self.assertEqual(rpc.requests, [])

    def test_start_workflow_enqueues_durable_child_with_idempotency_key(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        result = asyncio.run(
            ctx.start_workflow(
                "company_context_documents",
                {"scope": "slack_thread"},
                idempotency_key="company-context:slack-thread:42",
            )
        )

        self.assertEqual(result["task_id"], "task-child")
        self.assertEqual(
            rpc.requests,
            [
                {
                    "type": "ctx.workflow.start",
                    "workflow_name": "company_context_documents",
                    "input": {"scope": "slack_thread"},
                    "idempotency_key": "company-context:slack-thread:42",
                }
            ],
        )

    def test_post_to_slack_sends_optional_custom_identity(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        result = asyncio.run(
            ctx.post_to_slack(
                "U12345678",
                "Your date is approaching.",
                username="The Date Goblin",
                icon_emoji=":female_mage:",
            )
        )

        self.assertEqual(result["channel"], "U12345678")
        self.assertEqual(
            rpc.requests,
            [
                {
                    "type": "ctx.post_to_slack",
                    "channel": "U12345678",
                    "text": "Your date is approaching.",
                    "args": {
                        "username": "The Date Goblin",
                        "icon_emoji": ":female_mage:",
                    },
                }
            ],
        )

    def test_slack_methods_forward_optional_bot_id(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()
        ctx = host.WorkflowContext(
            rpc,
            run_id="run-123",
            task_id="task-456",
            workflow_name="sample",
        )

        asyncio.run(ctx.post_to_slack("C12345678", "hello", bot_id="deploy-bot"))
        asyncio.run(
            ctx.update_slack("C12345678", "1710000000.000100", "updated", bot_id="bot_abc")
        )
        asyncio.run(
            ctx.slack_buttons(
                "approve",
                channel="C12345678",
                text="Ship?",
                workflow="deploy",
                buttons={"yes": "Yes"},
                bot_id="deploy-bot",
            )
        )

        self.assertEqual(
            rpc.requests[0],
            {
                "type": "ctx.post_to_slack",
                "channel": "C12345678",
                "text": "hello",
                "args": {"bot_id": "deploy-bot"},
            },
        )
        self.assertEqual(
            rpc.requests[1],
            {
                "type": "ctx.update_slack",
                "bot_id": "bot_abc",
                "message": {
                    "channel": "C12345678",
                    "ts": "1710000000.000100",
                    "text": "updated",
                },
            },
        )
        post_buttons = [req for req in rpc.requests[2:] if req["type"] == "ctx.post_to_slack"]
        self.assertEqual(len(post_buttons), 1)
        self.assertEqual(post_buttons[0]["args"]["bot_id"], "deploy-bot")

    def test_create_pool_retries_transient_connection_failure(self) -> None:
        host = load_workflow_host()
        calls = []
        sleeps = []
        pool = FakePool()

        async def create_pool(database_url):
            calls.append(database_url)
            if len(calls) < 3:
                raise ConnectionRefusedError("postgres is still starting")
            return pool

        async def sleep(delay):
            sleeps.append(delay)

        fake_asyncpg = types.SimpleNamespace(create_pool=create_pool)

        with (
            patch.dict(os.environ, {"DATABASE_URL": "postgresql://example/db"}, clear=False),
            patch.dict(sys.modules, {"asyncpg": fake_asyncpg}),
            patch.object(host.asyncio, "sleep", sleep),
        ):
            result = asyncio.run(host.create_pool())

        self.assertIs(result, pool)
        self.assertEqual(calls, ["postgresql://example/db"] * 3)
        self.assertEqual(sleeps, [0.25, 0.5])

    def test_workflow_result_includes_grouping_identifiers(self) -> None:
        host = load_workflow_host()
        pool = FakePool()
        rpc = FakeRpc()

        async def handler(inp, ctx):
            self.assertEqual(inp, {"input": "value"})
            return {"ok": True, "seen_run_id": ctx.run_id}

        registered = host.RegisteredWorkflow(
            workflow_name="sample_workflow",
            source_path="workflows/sample.py",
            handler=handler,
            input_cls=None,
            webhooks=None,
            schedule=None,
        )

        async def create_pool():
            return pool

        with (
            patch.object(
                host,
                "discover_workflows",
                return_value={"sample_workflow": registered},
            ),
            patch.object(host, "create_pool", create_pool),
        ):
            payload = asyncio.run(
                host.run_workflow(
                    {
                        "type": "workflow.start",
                        "workflow_name": "sample_workflow",
                        "run_id": "run-123",
                        "task_id": "task-456",
                        "input": {"input": "value"},
                    },
                    rpc,
                )
            )

        self.assertEqual(
            payload,
            {
                "type": "workflow.result",
                "workflow_run_id": "run-123",
                "run_id": "run-123",
                "workflow_task_id": "task-456",
                "task_id": "task-456",
                "workflow_name": "sample_workflow",
                "result": {"ok": True, "seen_run_id": "run-123"},
            },
        )
        self.assertTrue(rpc.drained)
        self.assertTrue(pool.closed)

    def test_run_workflow_threads_agent_defaults_into_context(self) -> None:
        host = load_workflow_host()
        rpc = RequestRpc()

        async def handler(inp, ctx):
            return await ctx.agent_turn("do the thing")

        registered = host.RegisteredWorkflow(
            workflow_name="sample_workflow",
            source_path="workflows/sample.py",
            handler=handler,
            input_cls=None,
            webhooks=None,
            schedule=None,
            agent_defaults={"model": "claude-opus-4-8", "reasoning": "high"},
        )

        async def create_pool():
            return None

        with (
            patch.object(
                host,
                "discover_workflows",
                return_value={"sample_workflow": registered},
            ),
            patch.object(host, "create_pool", create_pool),
        ):
            payload = asyncio.run(
                host.run_workflow(
                    {
                        "type": "workflow.start",
                        "workflow_name": "sample_workflow",
                        "run_id": "run-123",
                        "task_id": "task-456",
                        "input": {},
                    },
                    rpc,
                )
            )

        self.assertEqual(
            payload["result"],
            {"model": "claude-opus-4-8", "reasoning": "high", "text": "do the thing"},
        )

    def test_load_workflow_file_reads_agent_defaults(self) -> None:
        host = load_workflow_host()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "defaults_workflow.py"
            path.write_text(
                "WORKFLOW_NAME = 'defaults_workflow'\n"
                "AGENT_DEFAULTS = {'model': 'claude-opus-4-8', 'reasoning': 'high'}\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            registered = host.load_workflow_file(path)

        assert registered is not None
        self.assertEqual(
            registered.agent_defaults,
            {"model": "claude-opus-4-8", "reasoning": "high"},
        )

    def test_load_workflow_file_reads_workflow_principal(self) -> None:
        host = load_workflow_host()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "principal_workflow.py"
            path.write_text(
                "WORKFLOW_NAME = 'principal_workflow'\n"
                "WORKFLOW_PRINCIPAL = True\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            registered = host.load_workflow_file(path)

        assert registered is not None
        self.assertEqual(host.normalize_principal(registered), True)

    def test_load_workflow_file_reads_workflow_principal_reference(self) -> None:
        host = load_workflow_host()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "principal_workflow.py"
            path.write_text(
                "WORKFLOW_NAME = 'principal_workflow'\n"
                "WORKFLOW_PRINCIPAL = ' finance-automation '\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            registered = host.load_workflow_file(path)

        assert registered is not None
        self.assertEqual(host.normalize_principal(registered), "finance-automation")

        registered.principal = " prn_01k2m3n4p5 "
        self.assertEqual(host.normalize_principal(registered), "prn_01k2m3n4p5")

    def test_load_workflow_file_reads_workflow_starters(self) -> None:
        host = load_workflow_host()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "starters_workflow.py"
            path.write_text(
                "WORKFLOW_NAME = 'starters_workflow'\n"
                "WORKFLOW_STARTERS = {' console ', 'admin'}\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            registered = host.load_workflow_file(path)

        assert registered is not None
        self.assertEqual(host.normalize_starters(registered), ["admin", "console"])

        registered.starters = None
        self.assertIsNone(host.normalize_starters(registered))

        registered.starters = "console"
        self.assertEqual(host.normalize_starters(registered), ["console"])

        # A declared but malformed value fails closed.
        registered.starters = True
        self.assertEqual(host.normalize_starters(registered), [])

    def test_workflow_name_from_source_reads_string_constant(self) -> None:
        host = load_workflow_host()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "named.py"
            path.write_text(
                "WORKFLOW_NAME: str = 'annotated_workflow'\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            self.assertEqual(host.workflow_name_from_source(path), "annotated_workflow")

            path.write_text(
                "WORKFLOW_NAME = 'x' + 'y'\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            self.assertIsNone(host.workflow_name_from_source(path))

    def test_discover_skips_disallowed_workflows_without_importing(self) -> None:
        host = load_workflow_host()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            marker = tmp_path / "imported.marker"
            (tmp_path / "blocked.py").write_text(
                f"open({str(marker)!r}, 'w').write('imported')\n"
                "WORKFLOW_NAME = 'blocked_workflow'\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            (tmp_path / "allowed.py").write_text(
                "WORKFLOW_NAME = 'allowed_workflow'\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            with patch.dict(
                os.environ,
                {
                    "WORKFLOW_DIRS": tmp,
                    "WORKFLOW_ENABLE_MODE": "allowlist",
                    "WORKFLOW_ALLOWED_NAMES": "allowed_workflow",
                },
                clear=False,
            ):
                discovered = host.discover_workflows()

        self.assertEqual(set(discovered), {"allowed_workflow"})
        self.assertFalse(marker.exists())

    def test_discover_loads_allowed_workflows_in_allowlist_mode(self) -> None:
        host = load_workflow_host()
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "allowed.py").write_text(
                "WORKFLOW_NAME = 'allowed_workflow'\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            with patch.dict(
                os.environ,
                {
                    "WORKFLOW_DIRS": tmp,
                    "WORKFLOW_ENABLE_MODE": "allowlist",
                    "WORKFLOW_ALLOWED_NAMES": "allowed_workflow,other",
                },
                clear=False,
            ):
                discovered = host.discover_workflows()

        self.assertEqual(set(discovered), {"allowed_workflow"})

    def test_discover_skips_non_constant_workflow_name_without_importing(self) -> None:
        host = load_workflow_host()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            marker = tmp_path / "imported.marker"
            (tmp_path / "dynamic.py").write_text(
                f"open({str(marker)!r}, 'w').write('imported')\n"
                "WORKFLOW_NAME = 'dynamic' + '_workflow'\n"
                "def handler(inp, ctx):\n"
                "    return None\n"
            )
            with patch.dict(
                os.environ,
                {
                    "WORKFLOW_DIRS": tmp,
                    "WORKFLOW_ENABLE_MODE": "all",
                },
                clear=False,
            ):
                discovered = host.discover_workflows()

        self.assertEqual(discovered, {})
        self.assertFalse(marker.exists())

    def test_slack_buttons_post_workflow_target_and_replay_message(self) -> None:
        source = '''
from api.workflow_engine import Button
WORKFLOW_NAME = "buttons"
async def handler(inp, ctx):
    return await ctx.slack_buttons(
        "review", channel=inp["channel"], text="Proceed?", workflow="review_release",
        input={"release_id": "release-1"},
        buttons={"approve": Button("Approve", style="primary"),
                 "reject": Button("Reject", style="danger"),
                 "later": "Decide later", "details": Button("Details")},
    )
'''
        message = {"ok": True, "channel": "C1", "ts": "1.0"}
        group_ids = []
        for channel, replay in [("C1", False), ("C1", True), ("C1", False)]:
            with self.subTest(channel=channel, replay=replay), self.workflow_host(source) as proc:
                self.send_host_message(proc, {
                    "type": "workflow.start", "workflow_name": "buttons",
                    "task_id": "task-1", "run_id": "run-1", "input": {"channel": channel},
                })
                posts = 0
                while True:
                    request = self.read_host_message(proc)
                    kind = request["type"]
                    if kind == "workflow.result":
                        self.assertEqual(request["result"], message)
                        break
                    if kind == "ctx.step.get":
                        self.assertEqual(request["step"], "review.post")
                        value = {"done": replay, "value": message if replay else None, "checkpoint_name": "review.post"}
                    elif kind == "ctx.post_to_slack":
                        posts += 1
                        self.assertEqual(request["channel"], "C1")
                        elements = request["args"]["blocks"][1]["elements"]
                        group_id = request["args"]["client_msg_id"]
                        group_ids.append(group_id)
                        self.assertEqual([b["action_id"] for b in elements], [
                            f"centaur.workflow.action:{group_id}:approve",
                            f"centaur.workflow.action:{group_id}:reject",
                            f"centaur.workflow.action:{group_id}:later",
                            f"centaur.workflow.action:{group_id}:details",
                        ])
                        self.assertEqual([b["text"]["text"] for b in elements], ["Approve", "Reject", "Decide later", "Details"])
                        self.assertEqual([b.get("style") for b in elements], ["primary", "danger", None, None])
                        for button in elements:
                            self.assertEqual(json.loads(button["value"]), {
                                "workflow_name": "review_release", "input": {"release_id": "release-1"},
                            })
                        value = message
                    elif kind == "ctx.step.put":
                        self.assertEqual(request["value"], message)
                        value = None
                    else:
                        self.fail(f"unexpected host output: {request}")
                    self.send_host_message(proc, {"type": "ctx.response", "request_id": request["request_id"], "ok": True, "value": value})
                self.assertEqual(posts, int(not replay))
                proc.wait(timeout=2)
                self.assertEqual(proc.returncode, 0)
        self.assertEqual(group_ids[0], group_ids[1])

    def test_button_configuration_is_validated_before_posting(self) -> None:
        source = """
from api.workflow_engine import Button
WORKFLOW_NAME = "buttons"
async def handler(inp, ctx):
    return await ctx.slack_buttons(
        "review", channel=inp.get("channel", "C1"), workflow="review_release",
        text=inp.get("text", "Proceed?"), input=inp.get("data", {}),
        buttons={"approve": Button("Approve", style=inp["style"])} if "style" in inp else inp.get("buttons", {"approve": "Approve"}),
    )
"""
        for inp in [{"buttons": {}}, {"channel": "general"}, {"channel": "#general"}, {"text": "x" * 3001}, {"data": {"large": "x" * 2000}},
                    {"buttons": {"bad:action": "Bad"}}, {"buttons": {"approve": "x" * 76}},
                    {"style": "blue"}, {"style": "default"}, {"style": ""}]:
            with self.subTest(input=inp), self.workflow_host(source) as proc:
                self.send_host_message(proc, {
                    "type": "workflow.start", "workflow_name": "buttons",
                    "task_id": "task-1", "run_id": "run-1", "input": inp,
                })
                self.assertEqual(self.read_host_message(proc)["type"], "workflow.error")
                proc.wait(timeout=2)

    def test_failed_workflow_host_exits_with_stdin_open(self) -> None:
        source = (
            "WORKFLOW_NAME = 'failing_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    raise RuntimeError('boom')\n"
        )
        with self.workflow_host(source) as proc:
            self.send_host_message(
                proc,
                {
                    "type": "workflow.start",
                    "run_id": "run-123",
                    "task_id": "task-456",
                    "workflow_name": "failing_workflow",
                    "input": {},
                },
            )

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.error")
            self.assertEqual(response["message"], "boom")
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_workflow_host_returns_result_after_context_response(self) -> None:
        source = (
            "WORKFLOW_NAME = 'agent_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    result = await ctx.agent_turn('summarize this')\n"
            "    return {'agent_result': result}\n"
        )
        with self.workflow_host(source) as proc:
            self.send_host_message(
                proc,
                {
                    "type": "workflow.start",
                    "run_id": "run-123",
                    "task_id": "task-456",
                    "workflow_name": "agent_workflow",
                    "input": {},
                },
            )

            request = self.read_host_message(proc)
            self.assertEqual(request["type"], "ctx.agent_turn")
            self.send_host_message(
                proc,
                {
                    "type": "ctx.response",
                    "request_id": request["request_id"],
                    "ok": True,
                    "value": {"text": "daily digest"},
                },
            )

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.result")
            self.assertEqual(
                response["result"],
                {"agent_result": {"text": "daily digest"}},
            )
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_workflow_host_round_trips_agent_batch_result(self) -> None:
        source = (
            "WORKFLOW_NAME = 'review_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    return await ctx.run_agents([\n"
            "        {'name': 'correctness', 'text': 'Review correctness'},\n"
            "        {'name': 'security', 'text': 'Review security'},\n"
            "    ], max_concurrency=2)\n"
        )
        with self.workflow_host(source) as proc:
            self.send_host_message(
                proc,
                {
                    "type": "workflow.start",
                    "run_id": "run-123",
                    "task_id": "task-456",
                    "workflow_name": "review_workflow",
                    "input": {},
                },
            )

            request = self.read_host_message(proc)
            self.assertEqual(request["type"], "ctx.run_agents")
            self.assertEqual(request["max_concurrency"], 2)
            self.assertEqual(
                [agent["name"] for agent in request["agents"]],
                ["correctness", "security"],
            )
            result = {
                "results": [
                    {
                        "index": 0,
                        "name": "correctness",
                        "ok": True,
                        "result": {"result_text": "looks good"},
                    },
                    {
                        "index": 1,
                        "name": "security",
                        "ok": False,
                        "error": "agent unavailable",
                    },
                ],
                "succeeded": 1,
                "failed": 1,
            }
            self.send_host_message(
                proc,
                {
                    "type": "ctx.response",
                    "request_id": request["request_id"],
                    "ok": True,
                    "value": result,
                },
            )

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.result")
            self.assertEqual(response["result"], result)
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_workflow_host_returns_error_after_failed_context_response(self) -> None:
        source = (
            "WORKFLOW_NAME = 'agent_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    return await ctx.agent_turn('summarize this')\n"
        )
        with self.workflow_host(source) as proc:
            self.send_host_message(
                proc,
                {
                    "type": "workflow.start",
                    "run_id": "run-123",
                    "task_id": "task-456",
                    "workflow_name": "agent_workflow",
                    "input": {},
                },
            )

            request = self.read_host_message(proc)
            self.assertEqual(request["type"], "ctx.agent_turn")
            self.send_host_message(
                proc,
                {
                    "type": "ctx.response",
                    "request_id": request["request_id"],
                    "ok": False,
                    "error": "agent unavailable",
                },
            )

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.error")
            self.assertEqual(response["message"], "agent unavailable")
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_workflow_host_finishes_active_workflow_after_stdin_eof(self) -> None:
        source = (
            "import asyncio\n"
            "WORKFLOW_NAME = 'slow_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    await asyncio.sleep(0.05)\n"
            "    return {'done': True}\n"
        )
        with self.workflow_host(source) as proc:
            self.send_host_message(
                proc,
                {
                    "type": "workflow.start",
                    "run_id": "run-123",
                    "task_id": "task-456",
                    "workflow_name": "slow_workflow",
                    "input": {},
                },
            )
            assert proc.stdin is not None
            proc.stdin.close()

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.result")
            self.assertEqual(response["result"], {"done": True})
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_malformed_input_cancels_active_workflow_cleanly(self) -> None:
        source = (
            "WORKFLOW_NAME = 'agent_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    return await ctx.agent_turn('summarize this')\n"
        )
        with self.workflow_host(source) as proc:
            self.send_host_message(
                proc,
                {
                    "type": "workflow.start",
                    "run_id": "run-123",
                    "task_id": "task-456",
                    "workflow_name": "agent_workflow",
                    "input": {},
                },
            )
            request = self.read_host_message(proc)
            self.assertEqual(request["type"], "ctx.agent_turn")
            assert proc.stdin is not None
            proc.stdin.write("this is not JSON\n")
            proc.stdin.flush()

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "host.error")
            self.assertIn("invalid workflow host input", response["message"])
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 1)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_concurrent_start_does_not_interrupt_active_workflow(self) -> None:
        source = (
            "WORKFLOW_NAME = 'agent_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    return await ctx.agent_turn('summarize this')\n"
        )
        start = {
            "type": "workflow.start",
            "run_id": "run-123",
            "task_id": "task-456",
            "workflow_name": "agent_workflow",
            "input": {},
        }
        with self.workflow_host(source) as proc:
            self.send_host_message(proc, start)
            request = self.read_host_message(proc)
            self.assertEqual(request["type"], "ctx.agent_turn")

            self.send_host_message(proc, start)
            rejection = self.read_host_message(proc)
            self.assertEqual(rejection["type"], "workflow.error")
            self.assertEqual(
                rejection["message"],
                "workflow host already has an active workflow",
            )

            self.send_host_message(
                proc,
                {
                    "type": "ctx.response",
                    "request_id": request["request_id"],
                    "ok": True,
                    "value": {"text": "done"},
                },
            )
            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.result")
            self.assertEqual(response["result"], {"text": "done"})
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_workflow_host_handles_multiple_context_responses(self) -> None:
        source = (
            "WORKFLOW_NAME = 'agent_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    first = await ctx.agent_turn('first')\n"
            "    second = await ctx.agent_turn('second')\n"
            "    return {'first': first, 'second': second}\n"
        )
        with self.workflow_host(source) as proc:
            self.send_host_message(
                proc,
                {
                    "type": "workflow.start",
                    "run_id": "run-123",
                    "task_id": "task-456",
                    "workflow_name": "agent_workflow",
                    "input": {},
                },
            )
            for expected_prompt in ("first", "second"):
                request = self.read_host_message(proc)
                self.assertEqual(request["type"], "ctx.agent_turn")
                self.assertEqual(request["args"]["text"], expected_prompt)
                self.send_host_message(
                    proc,
                    {
                        "type": "ctx.response",
                        "request_id": request["request_id"],
                        "ok": True,
                        "value": {"text": f"{expected_prompt} result"},
                    },
                )

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.result")
            self.assertEqual(
                response["result"],
                {
                    "first": {"text": "first result"},
                    "second": {"text": "second result"},
                },
            )
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_workflow_completion_wins_when_more_input_is_buffered(self) -> None:
        source = (
            "WORKFLOW_NAME = 'agent_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    return await ctx.agent_turn('summarize this')\n"
        )
        start = {
            "type": "workflow.start",
            "run_id": "run-123",
            "task_id": "task-456",
            "workflow_name": "agent_workflow",
            "input": {},
        }
        with self.workflow_host(source) as proc:
            self.send_host_message(proc, start)
            request = self.read_host_message(proc)
            self.assertEqual(request["type"], "ctx.agent_turn")

            assert proc.stdin is not None
            context_response = {
                "type": "ctx.response",
                "request_id": request["request_id"],
                "ok": True,
                "value": {"text": "done"},
            }
            proc.stdin.write(json.dumps(context_response) + "\n")
            proc.stdin.write(json.dumps(start) + "\n")
            proc.stdin.flush()

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.result")
            self.assertEqual(response["result"], {"text": "done"})
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_workflow_host_accepts_large_start_input(self) -> None:
        source = (
            "WORKFLOW_NAME = 'large_input_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    return {'size': len(inp['payload'])}\n"
        )
        payload = "x" * (128 * 1024)
        with self.workflow_host(source) as proc:
            self.send_host_message(
                proc,
                {
                    "type": "workflow.start",
                    "run_id": "run-123",
                    "task_id": "task-456",
                    "workflow_name": "large_input_workflow",
                    "input": {"payload": payload},
                },
            )

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.result")
            self.assertEqual(response["result"], {"size": len(payload)})
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")

    def test_workflow_host_accepts_large_context_response(self) -> None:
        source = (
            "WORKFLOW_NAME = 'agent_workflow'\n"
            "async def handler(inp, ctx):\n"
            "    result = await ctx.agent_turn('return a large result')\n"
            "    return {'size': len(result['text'])}\n"
        )
        result_text = "x" * (128 * 1024)
        with self.workflow_host(source) as proc:
            self.send_host_message(
                proc,
                {
                    "type": "workflow.start",
                    "run_id": "run-123",
                    "task_id": "task-456",
                    "workflow_name": "agent_workflow",
                    "input": {},
                },
            )
            request = self.read_host_message(proc)
            self.assertEqual(request["type"], "ctx.agent_turn")
            self.send_host_message(
                proc,
                {
                    "type": "ctx.response",
                    "request_id": request["request_id"],
                    "ok": True,
                    "value": {"text": result_text},
                },
            )

            response = self.read_host_message(proc)
            self.assertEqual(response["type"], "workflow.result")
            self.assertEqual(response["result"], {"size": len(result_text)})
            proc.wait(timeout=2)
            self.assertEqual(proc.returncode, 0)
            assert proc.stderr is not None
            self.assertEqual(proc.stderr.read(), "")


def http_json(method: str, url: str, body: dict | None = None) -> tuple[int, dict]:
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(url, data=data, method=method)
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.status, json.loads(response.read())
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read())


def discover(base: str, workflow_dir: str, **env: str) -> tuple[int, dict]:
    return http_json("POST", f"{base}/discover", {"workflow_dirs": workflow_dir, "env": env})


class DiscoveryServerTests(unittest.TestCase):
    @contextlib.contextmanager
    def discovery_server(self, timeout_seconds: float = 30) -> Iterator[str]:
        host = load_workflow_host()
        handler = type(
            "TestDiscoveryHandler",
            (host.DiscoveryRequestHandler,),
            {"timeout_seconds": timeout_seconds, "discovery_lock": threading.Lock()},
        )
        server = host.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_address[1]}"
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=10)

    def test_each_discovery_imports_the_current_workflow_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "first.py").write_text(
                'WORKFLOW_NAME = "first"\n\nasync def handler(inp, ctx):\n    return inp\n'
            )
            with self.discovery_server() as base:
                status, body = discover(base, tmp)
                self.assertEqual(status, 200)
                self.assertEqual([w["workflow_name"] for w in body["workflows"]], ["first"])

                (Path(tmp) / "second.py").write_text(
                    'WORKFLOW_NAME = "second"\n'
                    'SCHEDULE = {"schedule_id": "second", "interval_seconds": 60}\n\n'
                    "async def handler(inp, ctx):\n    return inp\n"
                )
                status, body = discover(base, tmp)
                self.assertEqual(status, 200)
                workflows = {w["workflow_name"]: w for w in body["workflows"]}
                self.assertEqual(sorted(workflows), ["first", "second"])
                self.assertEqual(workflows["second"]["schedule"]["interval_seconds"], 60)

    def test_a_failed_discovery_is_an_error_response(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            for filename in ("one.py", "two.py"):
                (Path(tmp) / filename).write_text(
                    'WORKFLOW_NAME = "same"\n\nasync def handler(inp, ctx):\n    return inp\n'
                )
            with self.discovery_server() as base:
                status, body = discover(base, tmp)
                self.assertEqual(status, 500)
                self.assertIn("duplicate workflow name", body["error"])

                (Path(tmp) / "two.py").unlink()
                status, body = discover(base, tmp)
                self.assertEqual(status, 200)
                self.assertEqual([w["workflow_name"] for w in body["workflows"]], ["same"])

    def test_output_from_workflow_code_does_not_affect_discovery(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "noisy.py").write_text(
                'print("loading noisy")\nWORKFLOW_NAME = "noisy"\n\n'
                "async def handler(inp, ctx):\n    return inp\n"
            )
            with self.discovery_server() as base:
                status, body = discover(base, tmp)
                self.assertEqual(status, 200)
                self.assertEqual([w["workflow_name"] for w in body["workflows"]], ["noisy"])

    def test_edits_to_imported_helper_modules_are_picked_up(self) -> None:
        with tempfile.TemporaryDirectory() as root:
            workflows = Path(root) / "workflows"
            (workflows / "helpers").mkdir(parents=True)
            (workflows / "__init__.py").write_text("")
            (workflows / "helpers" / "__init__.py").write_text("")
            helper = workflows / "helpers" / "schedule.py"
            helper.write_text("INTERVAL = 60\n")
            (workflows / "report.py").write_text(
                "from workflows.helpers.schedule import INTERVAL\n\n"
                'WORKFLOW_NAME = "report"\n'
                'SCHEDULE = {"schedule_id": "report", "interval_seconds": INTERVAL}\n\n'
                "async def handler(inp, ctx):\n    return inp\n"
            )
            with self.discovery_server() as base:
                status, body = discover(base, str(workflows))
                self.assertEqual(status, 200)
                self.assertEqual(body["workflows"][0]["schedule"]["interval_seconds"], 60)

                helper.write_text("INTERVAL = 120\n")
                status, body = discover(base, str(workflows))
                self.assertEqual(status, 200)
                self.assertEqual(body["workflows"][0]["schedule"]["interval_seconds"], 120)

    def test_module_level_config_reads_the_request_env(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "weekly.py").write_text(
                "import os\n\n"
                'WORKFLOW_NAME = "weekly"\n'
                'SCHEDULE = {"schedule_id": "weekly", "cron": "0 8 * * MON",\n'
                '            "enabled": os.environ.get("ENABLE_WEEKLY_WORKFLOW", "true") == "true"}\n\n'
                "async def handler(inp, ctx):\n    return inp\n"
            )
            with self.discovery_server() as base:
                status, body = discover(base, tmp, ENABLE_WEEKLY_WORKFLOW="false")
                self.assertEqual(status, 200)
                self.assertFalse(body["workflows"][0]["schedule"]["enabled"])
                # The env applies to one pass only.
                status, body = discover(base, tmp)
                self.assertTrue(body["workflows"][0]["schedule"]["enabled"])
                self.assertNotIn("ENABLE_WEEKLY_WORKFLOW", os.environ)

    def test_an_exiting_module_fails_the_pass_without_stopping_the_server(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "exits.py").write_text(
                'import sys\nWORKFLOW_NAME = "exits"\nsys.exit(3)\n'
            )
            with self.discovery_server() as base:
                status, body = discover(base, tmp)
                self.assertEqual(status, 500)
                self.assertIn("SystemExit", body["traceback"])
                self.assertEqual(http_json("GET", f"{base}/healthz")[0], 200)

                (Path(tmp) / "exits.py").unlink()
                self.assertEqual(discover(base, tmp), (200, {"workflows": []}))

    def test_a_hung_import_times_out_while_health_stays_up(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "hangs.py").write_text(
                'import time\nWORKFLOW_NAME = "hangs"\ntime.sleep(60)\n'
            )
            with self.discovery_server(timeout_seconds=1) as base:
                results: list[tuple[int, dict]] = []
                request = threading.Thread(target=lambda: results.append(discover(base, tmp)))
                request.start()
                self.assertEqual(http_json("GET", f"{base}/healthz")[0], 200)
                request.join(timeout=10)
                self.assertEqual(results[0][0], 504)

    def test_passes_do_not_share_env_and_see_workflow_dirs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "envy.py").write_text(
                "import os\n"
                'SEEN = os.environ.get("LEAKED", "unset")\n'
                'os.environ["LEAKED"] = "set-by-module"\n'
                'WORKFLOW_NAME = "envy"\n'
                'SCHEDULE = {"schedule_id": "envy", "interval_seconds": 60,\n'
                '            "input": {"seen": SEEN, "dirs": os.environ.get("WORKFLOW_DIRS")}}\n\n'
                "async def handler(inp, ctx):\n    return inp\n"
            )
            with self.discovery_server() as base:
                for _ in range(2):
                    status, body = discover(base, tmp)
                    self.assertEqual(status, 200)
                    self.assertEqual(
                        body["workflows"][0]["schedule"]["input"], {"seen": "unset", "dirs": tmp}
                    )
                self.assertNotIn("LEAKED", os.environ)

    def test_disabled_workflows_are_not_imported(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "kept.py").write_text(
                'WORKFLOW_NAME = "kept"\n\nasync def handler(inp, ctx):\n    return inp\n'
            )
            (Path(tmp) / "disabled.py").write_text('WORKFLOW_NAME = "disabled"\nraise SystemExit(1)\n')
            with self.discovery_server() as base:
                status, body = discover(
                    base, tmp, WORKFLOW_ENABLE_MODE="allowlist", WORKFLOW_ALLOWED_NAMES="kept"
                )
                self.assertEqual(status, 200)
                self.assertEqual([w["workflow_name"] for w in body["workflows"]], ["kept"])

    def test_unknown_paths_are_not_found(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with self.discovery_server() as base:
                self.assertEqual(http_json("GET", f"{base}/discover")[0], 404)
                self.assertEqual(http_json("POST", f"{base}/run")[0], 404)
                self.assertEqual(http_json("POST", f"{base}/discover", {"dirs": tmp})[0], 400)
                self.assertEqual(
                    http_json("POST", f"{base}/discover", {"workflow_dirs": tmp, "env": {"X": 1}})[0],
                    400,
                )


class LoopbackEgressProxyTests(unittest.TestCase):
    def test_start_egress_proxy_pops_token_and_sets_proxy_env(self) -> None:
        host = load_workflow_host()

        async def run_test() -> None:
            with patch.dict(
                os.environ,
                {
                    "CENTAUR_WORKFLOW_EGRESS_PROXY": "http://127.0.0.1:8080",
                    "CENTAUR_WORKFLOW_EGRESS_TOKEN": "secret-turn-token",
                },
                clear=False,
            ):
                os.environ.pop("NO_PROXY", None)
                os.environ.pop("no_proxy", None)
                os.environ.pop("CENTAUR_WORKFLOW_EGRESS_TOKEN_FILE", None)
                proxy = await host.start_egress_proxy()
                assert proxy is not None
                try:
                    self.assertNotIn("CENTAUR_WORKFLOW_EGRESS_TOKEN", os.environ)
                    expected = f"http://127.0.0.1:{proxy.port}"
                    self.assertEqual(os.environ["HTTP_PROXY"], expected)
                    self.assertEqual(os.environ["HTTPS_PROXY"], expected)
                    self.assertEqual(os.environ["http_proxy"], expected)
                    self.assertEqual(os.environ["https_proxy"], expected)
                    self.assertEqual(os.environ["NO_PROXY"], "localhost,127.0.0.1")
                    self.assertEqual(os.environ["no_proxy"], "localhost,127.0.0.1")
                finally:
                    await proxy.close()

        asyncio.run(run_test())

    def test_start_egress_proxy_pops_token_even_without_proxy_url(self) -> None:
        host = load_workflow_host()

        async def run_test() -> None:
            with patch.dict(
                os.environ,
                {
                    "CENTAUR_WORKFLOW_EGRESS_PROXY": "",
                    "CENTAUR_WORKFLOW_EGRESS_TOKEN": "secret-turn-token",
                },
                clear=False,
            ):
                proxy = await host.start_egress_proxy()
                self.assertIsNone(proxy)
                self.assertNotIn("CENTAUR_WORKFLOW_EGRESS_TOKEN", os.environ)

        asyncio.run(run_test())

    def test_loopback_proxy_injects_bearer_and_strips_client_auth_for_connect_and_http(self) -> None:
        host = load_workflow_host()

        async def run_test() -> None:
            received: list[tuple[str, dict[str, str], bytes]] = []

            async def handle_upstream(
                reader: asyncio.StreamReader, writer: asyncio.StreamWriter
            ) -> None:
                try:
                    buf = bytearray()
                    while b"\r\n\r\n" not in buf:
                        chunk = await reader.read(4096)
                        if not chunk:
                            return
                        buf.extend(chunk)
                    head, rest = bytes(buf).split(b"\r\n\r\n", 1)
                    lines = head.decode("latin-1").split("\r\n")
                    req_line = lines[0]
                    headers: dict[str, str] = {}
                    for line in lines[1:]:
                        k, v = line.split(":", 1)
                        headers[k.strip().lower()] = v.strip()

                    if req_line.startswith("CONNECT "):
                        writer.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        await writer.drain()
                        tunnel_data = rest or await reader.read(4096)
                        received.append((req_line, headers, tunnel_data))
                        writer.write(b"tunnel-echo:" + tunnel_data)
                        await writer.drain()
                    else:
                        received.append((req_line, headers, rest))
                        body = b'{"proxied":true}'
                        writer.write(
                            (
                                f"HTTP/1.1 200 OK\r\n"
                                f"Content-Type: application/json\r\n"
                                f"Content-Length: {len(body)}\r\n"
                                f"Connection: close\r\n\r\n"
                            ).encode("latin-1")
                            + body
                        )
                        await writer.drain()
                finally:
                    writer.close()
                    await writer.wait_closed()

            upstream = await asyncio.start_server(handle_upstream, "127.0.0.1", 0)
            upstream_port = upstream.sockets[0].getsockname()[1]
            proxy = host.LoopbackEgressProxy("127.0.0.1", upstream_port, "wf-turn-jwt-123")
            proxy_port = await proxy.start()
            try:
                async with upstream:
                    # 1. CONNECT request with spoofed client Proxy-Authorization
                    c_reader, c_writer = await asyncio.open_connection("127.0.0.1", proxy_port)
                    c_writer.write(
                        b"CONNECT api.example.com:443 HTTP/1.1\r\n"
                        b"Host: api.example.com:443\r\n"
                        b"Proxy-Authorization: Basic Zm9vOmJhcg==\r\n"
                        b"\r\n"
                    )
                    await c_writer.drain()
                    status_line = await asyncio.wait_for(c_reader.readuntil(b"\r\n\r\n"), timeout=5.0)
                    self.assertTrue(status_line.startswith(b"HTTP/1.1 200"))
                    c_writer.write(b"hello-tls")
                    await c_writer.drain()
                    tunnel_reply = await asyncio.wait_for(c_reader.read(4096), timeout=5.0)
                    self.assertEqual(tunnel_reply, b"tunnel-echo:hello-tls")
                    c_writer.close()
                    await c_writer.wait_closed()

                    # 2. Absolute-form http:// request with spoofed client Proxy-Authorization
                    h_reader, h_writer = await asyncio.open_connection("127.0.0.1", proxy_port)
                    h_writer.write(
                        b"GET http://api.example.com/v1/items HTTP/1.1\r\n"
                        b"Host: api.example.com\r\n"
                        b"Proxy-Authorization: Bearer attacker-token\r\n"
                        b"X-Custom: ok\r\n"
                        b"\r\n"
                    )
                    await h_writer.drain()
                    http_reply = await asyncio.wait_for(h_reader.read(), timeout=5.0)
                    self.assertIn(b'{"proxied":true}', http_reply)
                    h_writer.close()
                    await h_writer.wait_closed()
            finally:
                await proxy.close()

            self.assertEqual(len(received), 2)
            connect_req, connect_headers, connect_payload = received[0]
            self.assertEqual(connect_req, "CONNECT api.example.com:443 HTTP/1.1")
            self.assertEqual(connect_headers.get("proxy-authorization"), "Bearer wf-turn-jwt-123")
            self.assertEqual(connect_payload, b"hello-tls")

            http_req, http_headers, _ = received[1]
            self.assertEqual(http_req, "GET http://api.example.com/v1/items HTTP/1.1")
            self.assertEqual(http_headers.get("proxy-authorization"), "Bearer wf-turn-jwt-123")
            self.assertEqual(http_headers.get("x-custom"), "ok")

        asyncio.run(run_test())

    def test_configure_ca_bundle_concatenates_system_and_workflow_ca(self) -> None:
        host = load_workflow_host()
        with tempfile.TemporaryDirectory() as tmp:
            sys_ca = Path(tmp) / "sys.crt"
            wf_ca = Path(tmp) / "wf.crt"
            out_ca = Path(tmp) / "combined.crt"
            sys_ca.write_text("-----BEGIN CERTIFICATE-----\nSYS\n-----END CERTIFICATE-----")
            wf_ca.write_text("-----BEGIN CERTIFICATE-----\nWF\n-----END CERTIFICATE-----\n")

            with patch.dict(os.environ, {"CENTAUR_WORKFLOW_CA_CERT": str(wf_ca)}, clear=False):
                written = host.configure_ca_bundle(system_bundle=sys_ca, output_path=out_ca)
                self.assertEqual(written, out_ca)
                combined = out_ca.read_text()
                self.assertIn("SYS", combined)
                self.assertIn("WF", combined)
                self.assertEqual(os.environ["SSL_CERT_FILE"], str(out_ca))
                self.assertEqual(os.environ["REQUESTS_CA_BUNDLE"], str(out_ca))
                self.assertEqual(os.environ["CURL_CA_BUNDLE"], str(out_ca))

    def test_main_strips_egress_token_before_workflow_runs_and_proxies_http(self) -> None:
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

        host_path = Path(__file__).resolve().parents[1] / "workflow_host.py"
        seen_auth: list[str] = []

        class MockProxyHandler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                seen_auth.append(self.headers.get("Proxy-Authorization", ""))
                body = b"proxied-ok"
                self.send_response(200)
                self.send_header("Content-Type", "text/plain")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args) -> None:
                return

        mock_proxy = ThreadingHTTPServer(("127.0.0.1", 0), MockProxyHandler)
        proxy_port = mock_proxy.server_address[1]
        thread = threading.Thread(target=mock_proxy.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                (Path(tmp) / "egress_check.py").write_text(
                    "import os, urllib.request\n"
                    'WORKFLOW_NAME = "egress_check"\n'
                    "async def handler(inp, ctx):\n"
                    '    token_present = "CENTAUR_WORKFLOW_EGRESS_TOKEN" in os.environ\n'
                    '    with urllib.request.urlopen("http://example.test/ping", timeout=5) as resp:\n'
                    '        body = resp.read().decode("utf-8")\n'
                    '    return {"token_present": token_present, "body": body, "http_proxy": os.environ.get("HTTP_PROXY")}\n'
                )
                env = os.environ.copy()
                env["WORKFLOW_DIRS"] = tmp
                env["CENTAUR_WORKFLOW_EGRESS_PROXY"] = f"http://127.0.0.1:{proxy_port}"
                env["CENTAUR_WORKFLOW_EGRESS_TOKEN"] = "end-to-end-token"
                proc = subprocess.Popen(
                    [sys.executable, str(host_path)],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    env=env,
                )
                try:
                    assert proc.stdin is not None and proc.stdout is not None
                    proc.stdin.write(
                        json.dumps(
                            {
                                "type": "workflow.start",
                                "run_id": "run-e2e",
                                "task_id": "task-e2e",
                                "workflow_name": "egress_check",
                                "input": {},
                            }
                        )
                        + "\n"
                    )
                    proc.stdin.flush()
                    line = proc.stdout.readline()
                    reply = json.loads(line)
                    self.assertEqual(reply["type"], "workflow.result")
                    self.assertFalse(reply["result"]["token_present"])
                    self.assertEqual(reply["result"]["body"], "proxied-ok")
                    self.assertTrue(reply["result"]["http_proxy"].startswith("http://127.0.0.1:"))
                    self.assertEqual(seen_auth, ["Bearer end-to-end-token"])
                finally:
                    if proc.poll() is None:
                        proc.kill()
                    proc.wait(timeout=5)
                    for stream in (proc.stdin, proc.stdout, proc.stderr):
                        if stream is not None and not stream.closed:
                            stream.close()
        finally:
            mock_proxy.shutdown()
            mock_proxy.server_close()

    def test_start_egress_proxy_reads_token_file_and_preserves_no_proxy(self) -> None:
        host = load_workflow_host()

        async def run_test() -> None:
            with tempfile.TemporaryDirectory() as tmp:
                token_path = Path(tmp) / "egress-token"
                token_path.write_text("file-turn-token\n", encoding="utf-8")
                with patch.dict(
                    os.environ,
                    {
                        "CENTAUR_WORKFLOW_EGRESS_PROXY": "http://127.0.0.1:8080",
                        "CENTAUR_WORKFLOW_EGRESS_TOKEN_FILE": str(token_path),
                        "NO_PROXY": ".svc.cluster.local,localhost",
                        "no_proxy": "10.0.0.0/8",
                    },
                    clear=False,
                ):
                    os.environ.pop("CENTAUR_WORKFLOW_EGRESS_TOKEN", None)
                    proxy = await host.start_egress_proxy()
                    assert proxy is not None
                    try:
                        self.assertEqual(proxy._token, "file-turn-token")
                        self.assertEqual(
                            os.environ["NO_PROXY"],
                            ".svc.cluster.local,localhost,10.0.0.0/8,127.0.0.1",
                        )
                        self.assertEqual(os.environ["no_proxy"], os.environ["NO_PROXY"])
                    finally:
                        await proxy.close()

        asyncio.run(run_test())

    def test_start_egress_proxy_rejects_non_http_scheme(self) -> None:
        host = load_workflow_host()

        async def run_test() -> None:
            with patch.dict(
                os.environ,
                {
                    "CENTAUR_WORKFLOW_EGRESS_PROXY": "https://proxy.example.com:8443",
                    "CENTAUR_WORKFLOW_EGRESS_TOKEN": "secret-turn-token",
                },
                clear=False,
            ):
                os.environ.pop("CENTAUR_WORKFLOW_EGRESS_TOKEN_FILE", None)
                with self.assertRaisesRegex(RuntimeError, "http://"):
                    await host.start_egress_proxy()

        asyncio.run(run_test())

    def test_loopback_proxy_rejects_bare_lf_smuggling_and_malformed_heads(self) -> None:
        host = load_workflow_host()

        async def run_test() -> None:
            upstream_hits = 0

            async def handle_upstream(
                reader: asyncio.StreamReader, writer: asyncio.StreamWriter
            ) -> None:
                nonlocal upstream_hits
                upstream_hits += 1
                writer.close()
                await writer.wait_closed()

            upstream = await asyncio.start_server(handle_upstream, "127.0.0.1", 0)
            upstream_port = upstream.sockets[0].getsockname()[1]
            proxy = host.LoopbackEgressProxy("127.0.0.1", upstream_port, "wf-turn-jwt-123")
            proxy_port = await proxy.start()
            try:
                async with upstream:
                    bad_requests = [
                        # Bare LF in header value smuggling a second header
                        (
                            b"GET http://api.example.com/v1 HTTP/1.1\r\n"
                            b"Host: api.example.com\nProxy-Authorization: Bearer evil\r\n"
                            b"\r\n"
                        ),
                        # Bare LF in request line
                        b"GET http://api.example.com/v1 HTTP/1.1\nHost: api.example.com\r\n\r\n",
                        # Bare CR in header line
                        b"GET http://api.example.com/v1 HTTP/1.1\r\nHost: api.example.com\rX-Evil: 1\r\n\r\n",
                        # ASCII control character in header value
                        b"GET http://api.example.com/v1 HTTP/1.1\r\nHost: api.example.com\r\nX-Bad: a\x00b\r\n\r\n",
                        # Unsupported HTTP version
                        b"GET http://api.example.com/v1 HTTP/2.0\r\nHost: api.example.com\r\n\r\n",
                        # Extra whitespace / >3 parts in request line
                        b"GET http://api.example.com/v1 EXTRA HTTP/1.1\r\nHost: api.example.com\r\n\r\n",
                        # Empty header name
                        b"GET http://api.example.com/v1 HTTP/1.1\r\n: empty-name\r\n\r\n",
                    ]
                    for raw_request in bad_requests:
                        reader, writer = await asyncio.open_connection("127.0.0.1", proxy_port)
                        writer.write(raw_request)
                        await writer.drain()
                        reply = await asyncio.wait_for(reader.read(), timeout=5.0)
                        writer.close()
                        await writer.wait_closed()
                        self.assertTrue(
                            reply.startswith(b"HTTP/1.1 400 Bad Request"),
                            f"expected 400 for {raw_request!r}, got {reply!r}",
                        )
            finally:
                await proxy.close()

            self.assertEqual(upstream_hits, 0)

        asyncio.run(run_test())

        # Case-sensitive CONNECT matching: lowercase connect is not treated as CONNECT tunnel.
        proxy = host.LoopbackEgressProxy("127.0.0.1", 8080, "tok")
        rewritten = proxy._rewrite_request_head(
            b"connect api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443"
        )
        assert rewritten is not None
        is_connect, forwarded = rewritten
        self.assertFalse(is_connect)
        self.assertIn(b"Connection: close\r\n", forwarded)

    def test_loopback_proxy_returns_431_on_oversized_header_block(self) -> None:
        host = load_workflow_host()

        async def run_test() -> None:
            proxy = host.LoopbackEgressProxy("127.0.0.1", 1, "wf-turn-jwt-123")
            proxy_port = await proxy.start()
            try:
                reader, writer = await asyncio.open_connection("127.0.0.1", proxy_port)
                oversized = (
                    b"GET http://api.example.com/ HTTP/1.1\r\n"
                    b"Host: api.example.com\r\n"
                    b"X-Pad: "
                    + b"a" * (host.PROXY_HEADER_MAX_BYTES + 1024)
                    + b"\r\n\r\n"
                )
                writer.write(oversized)
                try:
                    await writer.drain()
                except ConnectionError:
                    pass
                reply = await asyncio.wait_for(reader.read(), timeout=5.0)
                writer.close()
                await writer.wait_closed()
                self.assertTrue(
                    reply.startswith(b"HTTP/1.1 431 Request Header Fields Too Large"),
                    f"expected 431, got {reply!r}",
                )
            finally:
                await proxy.close()

        asyncio.run(run_test())

    def test_loopback_proxy_returns_502_when_upstream_is_down(self) -> None:
        host = load_workflow_host()

        # Reserve an unused loopback port, then close it so connections fail immediately.
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", 0))
            closed_port = sock.getsockname()[1]

        async def run_test() -> None:
            proxy = host.LoopbackEgressProxy("127.0.0.1", closed_port, "wf-turn-jwt-123")
            proxy_port = await proxy.start()
            try:
                reader, writer = await asyncio.open_connection("127.0.0.1", proxy_port)
                writer.write(
                    b"GET http://api.example.com/ping HTTP/1.1\r\n"
                    b"Host: api.example.com\r\n"
                    b"\r\n"
                )
                await writer.drain()
                reply = await asyncio.wait_for(reader.read(), timeout=5.0)
                writer.close()
                await writer.wait_closed()
                self.assertTrue(
                    reply.startswith(b"HTTP/1.1 502 Bad Gateway"),
                    f"expected 502, got {reply!r}",
                )
            finally:
                await proxy.close()

        asyncio.run(run_test())

    def test_main_exits_cleanly_on_sigterm(self) -> None:
        host_path = Path(__file__).resolve().parents[1] / "workflow_host.py"
        with tempfile.TemporaryDirectory() as tmp:
            proc = subprocess.Popen(
                [sys.executable, str(host_path)],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env={**os.environ, "WORKFLOW_DIRS": tmp},
            )
            try:
                # Give main() time to enter the asyncio loop and install the SIGTERM handler.
                import time

                time.sleep(0.3)
                proc.send_signal(signal.SIGTERM)
                exit_code = proc.wait(timeout=5)
                self.assertEqual(exit_code, 0)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=2)
                for stream in (proc.stdin, proc.stdout, proc.stderr):
                    if stream is not None and not stream.closed:
                        stream.close()


if __name__ == "__main__":
    unittest.main()
