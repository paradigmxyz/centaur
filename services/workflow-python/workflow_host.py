#!/usr/bin/env python3
"""Python workflow host for api-rs Absurd workflows.

The host speaks newline-delimited JSON over stdin/stdout. It imports existing
Centaur workflow modules, runs ``handler(input, ctx)``, and delegates durable
context operations back to api-rs.

``workflow-host serve`` instead runs the workflow discovery service: a small
HTTP server whose ``POST /discover {"workflow_dirs": "a:b", "env": {...}}``
imports the workflows in those directories, with ``env`` (the env workflow-host
sandboxes get) applied, and returns their metadata. Each request runs in a
forked child, so imports, env changes, and exits stay out of the server. api-rs
calls it so that importing workflow modules, which runs their top-level code,
never happens in api-rs.
"""

from __future__ import annotations

import asyncio
import ast
import dataclasses
import importlib.util
import inspect
import json
import os
import select
import signal
import sys
import threading
import time
import traceback
import typing
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from api import metrics
from api.workflow_engine import WorkflowContext

DATABASE_CONNECT_ATTEMPTS = 5
DATABASE_CONNECT_BACKOFF_SECONDS = 0.25
DATABASE_CONNECT_BACKOFF_MAX_SECONDS = 2.0
DISCOVERY_PORT = 8090
DISCOVERY_TIMEOUT_SECONDS = 120.0
DEFAULT_WORKFLOW_CA_CERT = "/etc/centaur-workflow/ca.crt"
SYSTEM_CA_BUNDLE = "/etc/ssl/certs/ca-certificates.crt"
COMBINED_CA_BUNDLE = "/tmp/ca-certificates.crt"
PROXY_HEADER_MAX_BYTES = 256 * 1024
PROXY_HEADER_READ_TIMEOUT_SECONDS = 15.0
PROXY_UPSTREAM_CONNECT_TIMEOUT_SECONDS = 15.0
_HTTP_TCHAR_BYTES = frozenset(
    b"!#$%&'*+-.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
)


class ProtocolError(RuntimeError):
    pass


class _ProxyHeaderTooLarge(Exception):
    pass


class RpcClient:
    def __init__(self) -> None:
        self._next_request_id = 1
        self._pending: dict[str, asyncio.Future[Any]] = {}
        self._notifications: set[asyncio.Task[None]] = set()
        self._write_lock = asyncio.Lock()

    async def write(self, payload: dict[str, Any]) -> None:
        async with self._write_lock:
            sys.stdout.write(json.dumps(payload, separators=(",", ":"), default=str) + "\n")
            sys.stdout.flush()

    def notify(self, payload: dict[str, Any]) -> None:
        task = asyncio.create_task(self.write(payload))
        self._notifications.add(task)
        task.add_done_callback(self._notifications.discard)

    async def drain_notifications(self) -> None:
        if self._notifications:
            await asyncio.gather(*list(self._notifications), return_exceptions=True)

    async def request(self, payload: dict[str, Any]) -> Any:
        request_id = str(self._next_request_id)
        self._next_request_id += 1
        payload = dict(payload)
        payload["request_id"] = request_id
        loop = asyncio.get_running_loop()
        fut: asyncio.Future[Any] = loop.create_future()
        self._pending[request_id] = fut
        await self.write(payload)
        return await fut

    def resolve(self, response: dict[str, Any]) -> None:
        request_id = str(response.get("request_id") or "")
        fut = self._pending.pop(request_id, None)
        if fut is None:
            raise ProtocolError(f"response for unknown request_id {request_id!r}")
        if response.get("ok"):
            fut.set_result(response.get("value"))
        else:
            fut.set_exception(RuntimeError(str(response.get("error") or "context RPC failed")))


@dataclasses.dataclass
class RegisteredWorkflow:
    workflow_name: str
    source_path: str
    handler: Any
    input_cls: type | None
    webhooks: Any
    schedule: Any
    principal: Any = None
    starters: Any = None
    agent_defaults: dict[str, Any] | None = None


def workflow_dirs(raw: str | None = None) -> list[Path]:
    dirs = []
    if raw is None:
        raw = os.getenv("WORKFLOW_DIRS", "")
    for entry in raw.split(":"):
        entry = entry.strip()
        if entry:
            path = Path(entry).expanduser().resolve()
            if path.is_dir():
                dirs.append(path)
    return dirs


def workflow_allowed_names() -> set[str]:
    raw = os.getenv("WORKFLOW_ALLOWED_NAMES", "")
    return {
        name
        for name in (part.strip() for part in raw.replace(",", " ").split())
        if name
    }


def workflow_enabled(workflow_name: str) -> bool:
    mode = os.getenv("WORKFLOW_ENABLE_MODE", "").strip().lower()
    if not mode or mode == "all":
        return True
    if mode == "allowlist":
        return workflow_name.strip() in workflow_allowed_names()
    raise RuntimeError(f'WORKFLOW_ENABLE_MODE must be "all" or "allowlist", got {mode!r}')


def configure_workflow_import_paths(dirs: list[Path]) -> None:
    for directory in dirs:
        candidate_paths = [directory.parent, directory]
        if directory.name == "workflows":
            candidate_paths.append(directory.parent / "services" / "api")
        for path in candidate_paths:
            if path.is_dir() and str(path) not in sys.path:
                sys.path.insert(0, str(path))


def module_name_for(path: Path) -> str:
    return f"_centaur_workflow_host.{path.stem}_{abs(hash(str(path)))}"


def load_workflow_file(path: Path) -> RegisteredWorkflow | None:
    spec = importlib.util.spec_from_file_location(module_name_for(path), path)
    if spec is None or spec.loader is None:
        return None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)

    workflow_name = getattr(module, "WORKFLOW_NAME", None)
    handler = getattr(module, "handler", None)
    if not isinstance(workflow_name, str) or not callable(handler):
        return None
    agent_defaults = getattr(module, "AGENT_DEFAULTS", None)
    if not isinstance(agent_defaults, dict):
        agent_defaults = None
    return RegisteredWorkflow(
        workflow_name=workflow_name,
        source_path=str(path),
        handler=handler,
        input_cls=getattr(module, "Input", None),
        webhooks=getattr(module, "WEBHOOKS", None),
        schedule=getattr(module, "SCHEDULE", None),
        principal=getattr(module, "WORKFLOW_PRINCIPAL", None),
        starters=getattr(module, "WORKFLOW_STARTERS", None),
        agent_defaults=agent_defaults,
    )


def _constant_string(node: ast.AST | None) -> str | None:
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    return None


def workflow_name_from_source(path: Path) -> str | None:
    """Return ``WORKFLOW_NAME`` when it is a top-level string constant.

    Discovery uses this so ``WORKFLOW_ENABLE_MODE=allowlist`` can reject modules
    before ``exec_module`` runs their top-level code.
    """
    try:
        tree = ast.parse(path.read_text())
    except Exception:
        return None
    name: str | None = None
    saw_assignment = False
    for node in tree.body:
        value: ast.AST | None = None
        if isinstance(node, ast.Assign):
            if any(isinstance(target, ast.Name) and target.id == "WORKFLOW_NAME" for target in node.targets):
                value = node.value
        elif isinstance(node, ast.AnnAssign):
            target = node.target
            if isinstance(target, ast.Name) and target.id == "WORKFLOW_NAME":
                value = node.value
        if value is None:
            continue
        saw_assignment = True
        # Last assignment wins, matching Python module semantics.
        name = _constant_string(value)
    if not saw_assignment:
        return None
    return name


def discover_workflows(raw_dirs: str | None = None) -> dict[str, RegisteredWorkflow]:
    dirs = workflow_dirs(raw_dirs)
    configure_workflow_import_paths(dirs)
    discovered: dict[str, RegisteredWorkflow] = {}
    for directory in dirs:
        for path in sorted(directory.rglob("*.py")):
            if path.name == "__init__.py" or path.name.startswith("_"):
                continue
            workflow_name = workflow_name_from_source(path)
            if workflow_name is None:
                continue
            if not workflow_enabled(workflow_name):
                continue
            try:
                registered = load_workflow_file(path)
            except Exception as exc:
                print(f"workflow_load_error path={path} error={exc}", file=sys.stderr)
                continue
            if registered is None:
                continue
            if registered.workflow_name != workflow_name:
                print(
                    f"workflow_name_mismatch path={path} "
                    f"declared={workflow_name!r} loaded={registered.workflow_name!r}",
                    file=sys.stderr,
                )
                continue
            if registered.workflow_name in discovered:
                raise RuntimeError(f"duplicate workflow name {registered.workflow_name!r}")
            discovered[registered.workflow_name] = registered
    return discovered


def coerce_value(value: Any, target_type: type) -> Any:
    if not dataclasses.is_dataclass(target_type):
        return value
    if isinstance(value, target_type):
        return value
    if not isinstance(value, dict):
        return value
    fields = {field.name for field in dataclasses.fields(target_type)}
    try:
        hints = typing.get_type_hints(target_type)
    except Exception:
        hints = {}
    coerced = {}
    for key, raw in value.items():
        if key not in fields:
            continue
        hint = hints.get(key)
        if isinstance(hint, type) and dataclasses.is_dataclass(hint) and isinstance(raw, dict):
            coerced[key] = coerce_value(raw, hint)
        else:
            coerced[key] = raw
    return target_type(**coerced)


def coerce_input(raw: Any, input_cls: type | None) -> Any:
    if input_cls is None:
        return raw
    try:
        return coerce_value(raw, input_cls)
    except Exception:
        return raw


async def create_pool() -> Any:
    database_url = os.getenv("DATABASE_URL", "").strip()
    if not database_url:
        return None
    try:
        import asyncpg  # type: ignore
    except ImportError:
        return None

    last_error: Exception | None = None
    for attempt in range(1, DATABASE_CONNECT_ATTEMPTS + 1):
        try:
            return await asyncpg.create_pool(database_url)
        except Exception as exc:
            last_error = exc
            if attempt == DATABASE_CONNECT_ATTEMPTS:
                break
            delay = min(
                DATABASE_CONNECT_BACKOFF_MAX_SECONDS,
                DATABASE_CONNECT_BACKOFF_SECONDS * (2 ** (attempt - 1)),
            )
            print(
                "workflow_database_connect_retry "
                f"attempt={attempt} attempts={DATABASE_CONNECT_ATTEMPTS} "
                f"delay_seconds={delay} "
                f"error={type(exc).__name__}: {exc}",
                file=sys.stderr,
            )
            await asyncio.sleep(delay)
    assert last_error is not None
    raise last_error


def jsonable(value: Any) -> Any:
    if dataclasses.is_dataclass(value):
        return dataclasses.asdict(value)
    json.dumps(value, default=str)
    return value


def normalize_webhook_auth(auth: Any) -> dict[str, Any]:
    if auth is None or auth == "none":
        return {"type": "none"}
    if isinstance(auth, str):
        return {"type": auth}
    if isinstance(auth, dict):
        if "type" not in auth:
            return {"type": "none", **auth}
        return auth
    return {"type": "none"}


def normalize_webhook_spec(workflow: RegisteredWorkflow, raw: Any) -> dict[str, Any] | None:
    if not isinstance(raw, dict):
        return None
    spec = dict(raw)
    slug = spec.get("slug")
    if not isinstance(slug, str) or not slug.strip():
        return None
    spec["slug"] = slug.strip()
    spec["auth"] = normalize_webhook_auth(spec.get("auth"))
    return {
        "workflow_name": workflow.workflow_name,
        "source_path": workflow.source_path,
        "spec": spec,
    }


def normalize_webhooks(workflow: RegisteredWorkflow) -> list[dict[str, Any]]:
    raw = workflow.webhooks
    if raw is None:
        return []
    if isinstance(raw, dict):
        raw = [raw]
    if not isinstance(raw, list):
        return []
    return [
        spec
        for spec in (normalize_webhook_spec(workflow, item) for item in raw)
        if spec is not None
    ]


def normalize_schedule(workflow: RegisteredWorkflow) -> dict[str, Any] | None:
    raw = workflow.schedule
    if not isinstance(raw, dict):
        return None
    schedule = dict(raw)
    schedule.setdefault("schedule_id", workflow.workflow_name)
    schedule.setdefault("workflow_name", workflow.workflow_name)
    schedule.setdefault("source_path", workflow.source_path)
    return schedule


def normalize_principal(workflow: RegisteredWorkflow) -> bool | str | None:
    raw = workflow.principal
    if isinstance(raw, bool):
        return raw or None
    if isinstance(raw, str):
        reference = raw.strip()
        return reference or None
    return None


def normalize_starters(workflow: RegisteredWorkflow) -> list[str] | None:
    """Return the API caller classes allowed to start this workflow.

    ``None`` means undeclared (any caller with workflow write access). A
    declared but malformed value yields ``[]`` so no API caller may start it.
    """
    raw = workflow.starters
    if raw is None:
        return None
    if isinstance(raw, str):
        raw = [raw]
    if not isinstance(raw, (list, tuple, set, frozenset)) or not all(
        isinstance(starter, str) for starter in raw
    ):
        return []
    return sorted({starter.strip() for starter in raw if starter.strip()})


async def run_workflow(message: dict[str, Any], rpc: RpcClient) -> dict[str, Any]:
    workflows = discover_workflows()
    workflow_name = str(message.get("workflow_name") or "")
    registered = workflows.get(workflow_name)
    if registered is None:
        raise RuntimeError(f"unknown workflow_name {workflow_name!r}")

    pool = await create_pool()
    ctx = WorkflowContext(
        rpc,
        run_id=str(message.get("run_id") or ""),
        task_id=str(message.get("task_id") or ""),
        workflow_name=workflow_name,
        pool=pool,
        agent_defaults=registered.agent_defaults,
    )
    previous_metric_rpc = metrics.get_metric_rpc()
    metrics.set_metric_rpc(rpc)
    try:
        inp = coerce_input(message.get("input") or {}, registered.input_cls)
        result = registered.handler(inp, ctx)
        if inspect.isawaitable(result):
            result = await result
        return {
            "type": "workflow.result",
            "workflow_run_id": ctx.run_id,
            "run_id": ctx.run_id,
            "workflow_task_id": ctx.task_id,
            "task_id": ctx.task_id,
            "workflow_name": ctx.workflow_name,
            "result": jsonable(result),
        }
    finally:
        await rpc.drain_notifications()
        metrics.set_metric_rpc(previous_metric_rpc)
        if pool is not None:
            await pool.close()


def discovery_payload(raw_dirs: str) -> dict[str, Any]:
    """Import the workflows in ``raw_dirs`` and describe them."""
    workflows = discover_workflows(raw_dirs)
    return {
        "workflows": [
            {
                "workflow_name": workflow.workflow_name,
                "source_path": workflow.source_path,
                "webhooks": normalize_webhooks(workflow),
                "schedule": normalize_schedule(workflow),
                "principal": normalize_principal(workflow),
                "starters": normalize_starters(workflow),
            }
            for workflow in workflows.values()
        ],
    }


async def read_protocol_line(reader: asyncio.StreamReader, buffer: bytearray) -> bytes:
    search_from = 0
    while True:
        newline = buffer.find(b"\n", search_from)
        if newline >= 0:
            line = bytes(buffer[: newline + 1])
            del buffer[: newline + 1]
            return line

        search_from = len(buffer)
        chunk = await reader.read(64 * 1024)
        if chunk:
            buffer.extend(chunk)
            continue
        if buffer:
            line = bytes(buffer)
            buffer.clear()
            return line
        return b""


def configure_ca_bundle(
    ca_cert_path: str | Path | None = None,
    *,
    system_bundle: str | Path = SYSTEM_CA_BUNDLE,
    output_path: str | Path = COMBINED_CA_BUNDLE,
) -> Path | None:
    """Combine the system CA bundle with the workflow proxy CA cert if present."""
    raw_path = (
        str(ca_cert_path)
        if ca_cert_path is not None
        else os.getenv("CENTAUR_WORKFLOW_CA_CERT", DEFAULT_WORKFLOW_CA_CERT)
    ).strip()
    if not raw_path:
        return None
    cert_file = Path(raw_path)
    if not cert_file.is_file():
        return None
    extra_ca = cert_file.read_bytes()
    if not extra_ca.strip():
        return None

    parts: list[bytes] = []
    sys_file = Path(system_bundle)
    if sys_file.is_file():
        base_ca = sys_file.read_bytes()
        if base_ca:
            parts.append(base_ca if base_ca.endswith(b"\n") else base_ca + b"\n")
    parts.append(extra_ca if extra_ca.endswith(b"\n") else extra_ca + b"\n")

    out_file = Path(output_path)
    out_file.parent.mkdir(parents=True, exist_ok=True)
    out_file.write_bytes(b"".join(parts))

    bundle_str = str(out_file)
    os.environ["SSL_CERT_FILE"] = bundle_str
    os.environ["REQUESTS_CA_BUNDLE"] = bundle_str
    os.environ["CURL_CA_BUNDLE"] = bundle_str
    return out_file


class LoopbackEgressProxy:
    """Loopback HTTP/CONNECT proxy that injects ``Proxy-Authorization: Bearer``.

    Runs its asyncio server in a dedicated daemon thread so synchronous HTTP
    clients (e.g. ``requests``, ``urllib.request``) invoked inside workflow
    handlers cannot deadlock the proxy's event loop.
    """

    def __init__(self, upstream_host: str, upstream_port: int, token: str) -> None:
        self._upstream_host = upstream_host
        self._upstream_port = upstream_port
        self._token = token
        self._loop: asyncio.AbstractEventLoop | None = None
        self._thread: threading.Thread | None = None
        self._stop_event: asyncio.Event | None = None
        self._server: asyncio.AbstractServer | None = None
        self._active_tasks: set[asyncio.Task[None]] = set()
        self.port: int = 0

    async def start(self) -> int:
        ready = threading.Event()
        startup_error: list[BaseException] = []

        def _run_loop() -> None:
            loop = asyncio.new_event_loop()
            asyncio.set_event_loop(loop)
            self._loop = loop
            try:
                loop.run_until_complete(self._serve(ready, startup_error))
            finally:
                loop.close()

        self._thread = threading.Thread(
            target=_run_loop, name="workflow-egress-proxy", daemon=True
        )
        self._thread.start()
        await asyncio.to_thread(ready.wait)
        if startup_error:
            raise startup_error[0]
        return self.port

    async def _serve(
        self, ready: threading.Event, startup_error: list[BaseException]
    ) -> None:
        self._stop_event = asyncio.Event()
        try:
            self._server = await asyncio.start_server(self._on_connect, "127.0.0.1", 0)
            sockets = self._server.sockets
            assert sockets
            self.port = int(sockets[0].getsockname()[1])
        except BaseException as exc:
            startup_error.append(exc)
            ready.set()
            return
        ready.set()
        try:
            await self._stop_event.wait()
        finally:
            if self._server is not None:
                self._server.close()
            for task in list(self._active_tasks):
                if not task.done():
                    task.cancel()
            if self._active_tasks:
                await asyncio.gather(*list(self._active_tasks), return_exceptions=True)
            if self._server is not None:
                await self._server.wait_closed()
                self._server = None

    async def close(self) -> None:
        loop = self._loop
        stop_event = self._stop_event
        if loop is not None and stop_event is not None and not loop.is_closed():
            try:
                loop.call_soon_threadsafe(stop_event.set)
            except RuntimeError:
                pass
        thread = self._thread
        if thread is not None:
            await asyncio.to_thread(thread.join, 5.0)
            self._thread = None

    def _on_connect(
        self, client_reader: asyncio.StreamReader, client_writer: asyncio.StreamWriter
    ) -> None:
        task = asyncio.create_task(self._handle_client(client_reader, client_writer))
        self._active_tasks.add(task)
        task.add_done_callback(self._active_tasks.discard)

    async def _handle_client(
        self, client_reader: asyncio.StreamReader, client_writer: asyncio.StreamWriter
    ) -> None:
        upstream_writer: asyncio.StreamWriter | None = None
        try:
            try:
                head_and_rest = await asyncio.wait_for(
                    self._read_request_head(client_reader),
                    timeout=PROXY_HEADER_READ_TIMEOUT_SECONDS,
                )
            except _ProxyHeaderTooLarge:
                client_writer.write(
                    b"HTTP/1.1 431 Request Header Fields Too Large\r\n"
                    b"Content-Length: 0\r\nConnection: close\r\n\r\n"
                )
                await client_writer.drain()
                return
            except TimeoutError:
                client_writer.write(
                    b"HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                await client_writer.drain()
                return
            if head_and_rest is None:
                return
            head, remainder = head_and_rest
            rewritten = self._rewrite_request_head(head)
            if rewritten is None:
                client_writer.write(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                await client_writer.drain()
                return
            is_connect, forwarded_head = rewritten

            try:
                upstream_reader, upstream_writer = await asyncio.wait_for(
                    asyncio.open_connection(self._upstream_host, self._upstream_port),
                    timeout=PROXY_UPSTREAM_CONNECT_TIMEOUT_SECONDS,
                )
            except (OSError, TimeoutError):
                client_writer.write(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                await client_writer.drain()
                return

            upstream_writer.write(forwarded_head)
            if remainder:
                upstream_writer.write(remainder)
            await upstream_writer.drain()

            async def pipe(src: asyncio.StreamReader, dst: asyncio.StreamWriter) -> None:
                try:
                    while True:
                        chunk = await src.read(65536)
                        if not chunk:
                            break
                        dst.write(chunk)
                        await dst.drain()
                except (ConnectionError, BrokenPipeError, OSError):
                    pass
                finally:
                    try:
                        if dst.can_write_eof() and not dst.is_closing():
                            dst.write_eof()
                    except OSError:
                        pass

            c2u = asyncio.create_task(pipe(client_reader, upstream_writer))
            u2c = asyncio.create_task(pipe(upstream_reader, client_writer))
            try:
                if is_connect:
                    await asyncio.gather(c2u, u2c, return_exceptions=True)
                else:
                    done, pending = await asyncio.wait(
                        {c2u, u2c}, return_when=asyncio.FIRST_COMPLETED
                    )
                    if u2c in done:
                        for task in pending:
                            task.cancel()
                        await asyncio.gather(*pending, return_exceptions=True)
                    else:
                        await u2c
            finally:
                for task in (c2u, u2c):
                    if not task.done():
                        task.cancel()
                await asyncio.gather(c2u, u2c, return_exceptions=True)
        except Exception:
            pass
        finally:
            for writer in (upstream_writer, client_writer):
                if writer is not None:
                    try:
                        writer.close()
                        await writer.wait_closed()
                    except Exception:
                        pass

    async def _read_request_head(
        self, reader: asyncio.StreamReader
    ) -> tuple[bytes, bytes] | None:
        buf = bytearray()
        while True:
            sep = buf.find(b"\r\n\r\n")
            if sep != -1:
                if sep > PROXY_HEADER_MAX_BYTES:
                    raise _ProxyHeaderTooLarge()
                return bytes(buf[:sep]), bytes(buf[sep + 4 :])
            if len(buf) > PROXY_HEADER_MAX_BYTES + 3:
                raise _ProxyHeaderTooLarge()
            chunk = await reader.read(8192)
            if not chunk:
                return None
            buf.extend(chunk)

    def _rewrite_request_head(self, head: bytes) -> tuple[bool, bytes] | None:
        lines = head.split(b"\r\n")
        if not lines or not lines[0]:
            return None
        request_line = lines[0]
        if any(b < 0x20 or b == 0x7F for b in request_line):
            return None
        parts = request_line.split(b" ")
        if len(parts) != 3:
            return None
        method, target, version = parts
        if (
            not method
            or not target
            or version not in (b"HTTP/1.0", b"HTTP/1.1")
            or not all(b in _HTTP_TCHAR_BYTES for b in method)
        ):
            return None
        is_connect = method == b"CONNECT"

        out_lines = [request_line]
        for raw_line in lines[1:]:
            if not raw_line:
                return None
            colon = raw_line.find(b":")
            if colon <= 0:
                return None
            raw_name = raw_line[:colon]
            raw_value = raw_line[colon + 1 :]
            if not all(b in _HTTP_TCHAR_BYTES for b in raw_name):
                return None
            if any((b < 0x20 and b != 0x09) or b == 0x7F for b in raw_value):
                return None
            header_name = raw_name.lower()
            if header_name == b"proxy-authorization":
                continue
            if not is_connect and header_name in (b"connection", b"proxy-connection"):
                continue
            out_lines.append(raw_line)

        out_lines.append(f"Proxy-Authorization: Bearer {self._token}".encode("latin-1"))
        if not is_connect:
            out_lines.append(b"Connection: close")

        return is_connect, b"\r\n".join(out_lines) + b"\r\n\r\n"


def _merge_no_proxy(*values: str) -> str:
    entries: list[str] = []
    seen: set[str] = set()
    for raw in (*values, "localhost", "127.0.0.1"):
        for item in raw.split(","):
            entry = item.strip()
            if not entry:
                continue
            key = entry.lower()
            if key not in seen:
                seen.add(key)
                entries.append(entry)
    return ",".join(entries)


async def start_egress_proxy() -> LoopbackEgressProxy | None:
    """Start a loopback proxy forwarder when egress proxy and token are configured.

    This forwarder is a local convenience shim that injects
    ``Proxy-Authorization: Bearer`` for standard HTTP clients (``requests``,
    ``httpx``, ``urllib``) that do not natively attach bearer proxy auth; it is
    not a security boundary against code running inside the workflow pod.
    """
    env_token = os.environ.pop("CENTAUR_WORKFLOW_EGRESS_TOKEN", "").strip()
    token_file = os.getenv("CENTAUR_WORKFLOW_EGRESS_TOKEN_FILE", "").strip()
    raw_proxy = os.getenv("CENTAUR_WORKFLOW_EGRESS_PROXY", "").strip()
    if not raw_proxy:
        return None
    if token_file:
        path = Path(token_file)
        if not path.is_file():
            raise RuntimeError(
                f"CENTAUR_WORKFLOW_EGRESS_TOKEN_FILE does not exist: {token_file!r}"
            )
        token = path.read_text(encoding="utf-8").strip()
    else:
        token = env_token
    if not token:
        return None
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in token):
        raise RuntimeError("invalid workflow egress token")
    parsed = urllib.parse.urlsplit(raw_proxy)
    if parsed.scheme.lower() != "http":
        raise RuntimeError(
            f"CENTAUR_WORKFLOW_EGRESS_PROXY must use http:// scheme: {raw_proxy!r}"
        )
    host = parsed.hostname
    if not host:
        raise RuntimeError(f"invalid CENTAUR_WORKFLOW_EGRESS_PROXY: {raw_proxy!r}")
    port = parsed.port or 80

    proxy = LoopbackEgressProxy(host, port, token)
    listen_port = await proxy.start()
    proxy_url = f"http://127.0.0.1:{listen_port}"
    os.environ["HTTP_PROXY"] = proxy_url
    os.environ["HTTPS_PROXY"] = proxy_url
    os.environ["http_proxy"] = proxy_url
    os.environ["https_proxy"] = proxy_url
    merged_no_proxy = _merge_no_proxy(os.getenv("NO_PROXY", ""), os.getenv("no_proxy", ""))
    os.environ["NO_PROXY"] = merged_no_proxy
    os.environ["no_proxy"] = merged_no_proxy
    return proxy


async def main() -> int:
    rpc = RpcClient()
    active_workflow: asyncio.Task[dict[str, Any]] | None = None
    egress_proxy: LoopbackEgressProxy | None = None
    transport: asyncio.BaseTransport | None = None
    stdin_read: asyncio.Task[bytes] | None = None

    loop = asyncio.get_running_loop()
    main_task = asyncio.current_task()
    terminated = False

    def _handle_sigterm() -> None:
        nonlocal terminated
        if terminated:
            return
        terminated = True
        if main_task is not None and not main_task.done():
            main_task.cancel()

    sigterm_installed = False
    try:
        loop.add_signal_handler(signal.SIGTERM, _handle_sigterm)
        sigterm_installed = True
    except (NotImplementedError, RuntimeError):
        pass

    async def workflow_response(task: asyncio.Task[dict[str, Any]]) -> dict[str, Any]:
        try:
            return await task
        except Exception as exc:
            return {
                "type": "workflow.error",
                "message": str(exc),
                "traceback": traceback.format_exc(),
            }

    try:
        try:
            configure_ca_bundle()
            egress_proxy = await start_egress_proxy()
        except Exception as exc:
            await rpc.write(
                {
                    "type": "host.error",
                    "message": f"failed to configure workflow egress proxy: {exc}",
                    "traceback": traceback.format_exc(),
                }
            )
            return 1

        reader = asyncio.StreamReader()
        protocol = asyncio.StreamReaderProtocol(reader)
        try:
            transport, _ = await loop.connect_read_pipe(lambda: protocol, sys.stdin)
        except Exception as exc:
            await rpc.write(
                {
                    "type": "host.error",
                    "message": f"failed to read workflow host input: {exc}",
                    "traceback": traceback.format_exc(),
                }
            )
            return 1

        stdin_buffer = bytearray()

        while True:
            if active_workflow is None:
                line = await read_protocol_line(reader, stdin_buffer)
            else:
                stdin_read = asyncio.create_task(
                    read_protocol_line(reader, stdin_buffer)
                )
                done, _ = await asyncio.wait(
                    {stdin_read, active_workflow},
                    return_when=asyncio.FIRST_COMPLETED,
                )
                if active_workflow in done:
                    await rpc.write(await workflow_response(active_workflow))
                    active_workflow = None
                    return 0
                line = stdin_read.result()
                stdin_read = None

            if line == b"":
                if active_workflow is not None:
                    await rpc.write(await workflow_response(active_workflow))
                    active_workflow = None
                return 0

            try:
                message = json.loads(line)
                if not isinstance(message, dict):
                    raise ProtocolError("workflow host input must be a JSON object")
            except Exception as exc:
                await rpc.write(
                    {
                        "type": "host.error",
                        "message": f"invalid workflow host input: {exc}",
                        "traceback": traceback.format_exc(),
                    }
                )
                return 1

            message_type = message.get("type")
            try:
                if message_type == "ctx.response":
                    rpc.resolve(message)
                    continue
                if message_type == "workflow.start":
                    if active_workflow is not None:
                        await rpc.write(
                            {
                                "type": "workflow.error",
                                "message": "workflow host already has an active workflow",
                            }
                        )
                        continue
                    active_workflow = asyncio.create_task(run_workflow(message, rpc))
                    continue
                raise ProtocolError(f"unknown message type {message_type!r}")
            except Exception as exc:
                await rpc.write(
                    {
                        "type": "host.error",
                        "message": str(exc),
                        "traceback": traceback.format_exc(),
                    }
                )
    except asyncio.CancelledError:
        if terminated:
            return 0
        raise
    finally:
        if sigterm_installed:
            loop.remove_signal_handler(signal.SIGTERM)
        if transport is not None:
            transport.close()
        remaining = [task for task in (stdin_read, active_workflow) if task is not None]
        for task in remaining:
            if not task.done():
                task.cancel()
        if remaining:
            await asyncio.gather(*remaining, return_exceptions=True)
        if egress_proxy is not None:
            await egress_proxy.close()


def discover_in_child(
    raw_dirs: str, env: dict[str, str], timeout_seconds: float = DISCOVERY_TIMEOUT_SECONDS
) -> tuple[int, dict[str, Any]]:
    """Run one discovery pass in a forked child and return (HTTP status, body).

    The child starts from the server's clean state, so every pass imports the
    current workflow files, and nothing a module does at import (env changes,
    cached modules, ``sys.exit``) reaches the server or the next pass.
    """
    read_fd, write_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        try:
            os.close(read_fd)
            try:
                os.environ.update(env)
                os.environ["WORKFLOW_DIRS"] = raw_dirs
                result: dict[str, Any] = {"status": 200, "body": discovery_payload(raw_dirs)}
            except BaseException as exc:  # noqa: BLE001 - report anything workflow code raises
                result = {
                    "status": 500,
                    "body": {"error": str(exc) or type(exc).__name__, "traceback": traceback.format_exc()},
                }
            with os.fdopen(write_fd, "wb") as out:
                out.write(json.dumps(result, default=str).encode("utf-8"))
        finally:
            # Never return into the server's request loop from the child.
            os._exit(0)

    os.close(write_fd)
    chunks: list[bytes] = []
    deadline = time.monotonic() + timeout_seconds
    with os.fdopen(read_fd, "rb", buffering=0) as result_pipe:
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([result_pipe], [], [], remaining)[0]:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
                return 504, {"error": f"workflow discovery did not finish within {timeout_seconds:g}s"}
            chunk = result_pipe.read(65536)
            if not chunk:
                break
            chunks.append(chunk)
    _, status = os.waitpid(pid, 0)
    if not chunks:
        return 500, {"error": f"workflow discovery process exited ({status}) without a result"}
    result = json.loads(b"".join(chunks))
    return result["status"], result["body"]


class DiscoveryRequestHandler(BaseHTTPRequestHandler):
    server_version = "centaur-workflow-discovery"
    # One pass at a time; /healthz is served on other threads meanwhile.
    discovery_lock = threading.Lock()
    timeout_seconds = DISCOVERY_TIMEOUT_SECONDS

    def do_GET(self) -> None:
        if self.path == "/healthz":
            self._send_json(200, {"ok": True})
            return
        self._send_json(404, {"error": "not found"})

    def do_POST(self) -> None:
        if self.path != "/discover":
            self._send_json(404, {"error": "not found"})
            return
        try:
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)))
            raw_dirs = body["workflow_dirs"]
            env = body.get("env", {})
            if not isinstance(raw_dirs, str) or not isinstance(env, dict):
                raise TypeError("workflow_dirs must be a string and env an object")
            if not all(isinstance(k, str) and isinstance(v, str) for k, v in env.items()):
                raise TypeError("env values must be strings")
        except (ValueError, KeyError, TypeError, AttributeError) as exc:
            self._send_json(400, {"error": f'expected {{"workflow_dirs": "...", "env": {{...}}}}: {exc}'})
            return
        with self.discovery_lock:
            status, payload = discover_in_child(raw_dirs, env, self.timeout_seconds)
        if status != 200:
            print(f"workflow_discovery_failed status={status} error={payload.get('error')}", file=sys.stderr)
        self._send_json(status, payload)

    def _send_json(self, status: int, body: dict[str, Any]) -> None:
        payload = json.dumps(body, separators=(",", ":"), default=str).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: Any) -> None:
        if self.path != "/healthz":
            print(f"workflow_discovery_request {format % args}", file=sys.stderr)


def serve_discovery() -> int:
    server = ThreadingHTTPServer(("0.0.0.0", DISCOVERY_PORT), DiscoveryRequestHandler)
    print(f"workflow_discovery_listening port={DISCOVERY_PORT}", file=sys.stderr)
    try:
        server.serve_forever()
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    if sys.argv[1:] == ["serve"]:
        raise SystemExit(serve_discovery())
    raise SystemExit(asyncio.run(main()))
