from __future__ import annotations

import json
from functools import partial

import httpx
import pytest
from centaur_tool_dune import cli
from typer.testing import CliRunner

from centaur_sdk.tool_sdk import ToolContext, reset_tool_context, set_tool_context


@pytest.mark.parametrize(
    "args",
    [["query", "123", "--json"], ["raw", "/query/123"]],
)
def test_query_commands_use_sdk_credentials_without_local_key(monkeypatch, args) -> None:
    monkeypatch.delenv("DUNE_API_KEY", raising=False)
    monkeypatch.setattr(cli, "_client", None)
    requests = []
    payload = {"query_id": 123, "name": "Example query"}

    def handler(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        return httpx.Response(200, json=payload)

    monkeypatch.setattr(
        httpx,
        "Client",
        partial(httpx.Client, transport=httpx.MockTransport(handler)),
    )
    token = set_tool_context(
        ToolContext(name="dune", secrets={"DUNE_API_KEY": "proxy-placeholder"})
    )
    try:
        result = CliRunner().invoke(cli.app, args)

        assert result.exit_code == 0, result.output
        assert json.loads(result.output) == payload
        assert len(requests) == 1
        assert requests[0].method == "GET"
        assert str(requests[0].url) == "https://api.dune.com/api/v1/query/123"
        assert requests[0].headers["X-Dune-API-Key"] == "proxy-placeholder"
    finally:
        if cli._client is not None:
            cli._client.close()
        reset_tool_context(token)


def _mock_dune_client(monkeypatch, status_state: str, requests: list) -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        path = request.url.path
        if path.endswith("/execute"):
            return httpx.Response(
                200, json={"execution_id": "exec-1", "state": "QUERY_STATE_PENDING"}
            )
        if path.endswith("/status"):
            return httpx.Response(200, json={"execution_id": "exec-1", "state": status_state})
        if path.endswith("/results"):
            return httpx.Response(
                200,
                json={
                    "execution_id": "exec-1",
                    "state": status_state,
                    "result": {
                        "rows": [{"block": 1}],
                        "metadata": {"column_names": ["block"]},
                    },
                },
            )
        return httpx.Response(404, json={"error": "unexpected path"})

    client = cli.DuneClient(api_key="test-key")
    client._client = httpx.Client(
        base_url="https://api.dune.com/api/v1",
        transport=httpx.MockTransport(handler),
    )
    monkeypatch.setattr(cli, "_client", client)
    monkeypatch.setattr(cli.time, "sleep", lambda _seconds: None)


def test_run_returns_rows_for_partially_completed_execution(monkeypatch) -> None:
    requests: list = []
    _mock_dune_client(monkeypatch, "QUERY_STATE_COMPLETED_PARTIAL", requests)

    result = CliRunner().invoke(cli.app, ["run", "123", "--timeout", "0.2"])

    assert result.exit_code == 0, result.output
    assert "│ 1 " in result.output
    assert [r.url.path for r in requests] == [
        "/api/v1/query/123/execute",
        "/api/v1/execution/exec-1/status",
        "/api/v1/execution/exec-1/results",
    ]


def test_results_accepts_partially_completed_execution(monkeypatch) -> None:
    requests: list = []
    _mock_dune_client(monkeypatch, "QUERY_STATE_COMPLETED_PARTIAL", requests)

    result = CliRunner().invoke(cli.app, ["results", "exec-1"])

    assert result.exit_code == 0, result.output
    assert "│ 1 " in result.output


def test_run_stops_polling_expired_execution(monkeypatch) -> None:
    requests: list = []
    _mock_dune_client(monkeypatch, "QUERY_STATE_EXPIRED", requests)

    result = CliRunner().invoke(cli.app, ["run", "123", "--timeout", "0.2"])

    assert result.exit_code == 1
    assert "expired" in result.output
    assert [r.url.path for r in requests] == [
        "/api/v1/query/123/execute",
        "/api/v1/execution/exec-1/status",
    ]
