"""Tests for the OpenAI-compatible streaming provider client (KEL-6)."""

from __future__ import annotations

import asyncio
import json
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace
from typing import Any, Iterator

import httpx
import pytest

from kernel.config import KernelConfig
from kernel.provider import (
    ChatRequest,
    ProviderFailure,
    StreamEnd,
    TextDelta,
    ProviderClient,
    ToolCallReady,
    UsageReport,
    classify_status,
)
from kernel.provider_endpoint import (
    ProviderEndpointError,
    parse_provider_endpoint,
)
from kernel.providers import openai_compatible as provider_module
from kernel.providers.registry import ProviderPricing, ProviderSpec, build_provider

API_KEY = "test-key-not-a-real-secret"
BASE_URL = "https://provider.example.test/v1"


@pytest.mark.parametrize("suffix", ("//", " "))
def test_provider_spec_cannot_normalize_an_invalid_destination(suffix: str) -> None:
    spec = ProviderSpec(
        name="test-provider",
        base_url=BASE_URL + suffix,
        api_key_env="KELP_PROVIDER_API_KEY",
        default_model="test-model",
        pricing=ProviderPricing(0.0, 0.0),
    )
    client = build_provider(spec)
    assert isinstance(client, ProviderClient)
    config = client.config
    assert isinstance(config, KernelConfig)
    try:
        assert config.base_url == BASE_URL + suffix
        with pytest.raises(ProviderEndpointError):
            _ = config.endpoint
    finally:
        asyncio.run(client.aclose())


def sse(*chunks: Any, done: bool = True) -> str:
    body = "\n\n".join(f"data: {json.dumps(chunk)}" for chunk in chunks)
    if done:
        body += "\n\ndata: [DONE]"
    return body + "\n\n"


def client_with(handler: Any) -> ProviderClient:
    config = KernelConfig(api_key=API_KEY, base_url=BASE_URL)
    transport = httpx.MockTransport(handler)
    http = httpx.AsyncClient(transport=transport)
    return ProviderClient(config, client=http)


def request() -> ChatRequest:
    return ChatRequest(
        model="nvidia/nemotron-3.5-super-vl",
        messages=[{"role": "user", "content": "hello"}],
        tools=[{"type": "function", "function": {"name": "web.search", "parameters": {}}}],
        max_tokens=256,
    )


def drain(client: ProviderClient) -> list[Any]:
    async def run() -> list[Any]:
        async with client:
            return [event async for event in client.stream(request())]

    return asyncio.run(run())


def test_text_stream_and_usage() -> None:
    captured: dict[str, Any] = {}

    def handler(req: httpx.Request) -> httpx.Response:
        captured["body"] = json.loads(req.content)
        return httpx.Response(
            200,
            text=sse(
                {"choices": [{"delta": {"role": "assistant"}}]},
                {"choices": [{"delta": {"content": "Hel"}}]},
                {"choices": [{"delta": {"content": "lo"}, "finish_reason": "stop"}]},
                {"choices": [], "usage": {"prompt_tokens": 11, "completion_tokens": 2, "total_tokens": 13}},
            ),
        )

    events = drain(client_with(handler))
    assert [e.text for e in events if isinstance(e, TextDelta)] == ["Hel", "lo"]
    assert UsageReport(11, 2, 13) in events
    assert events[-1] == StreamEnd("stop")
    body = captured["body"]
    assert body["stream"] is True
    assert body["stream_options"] == {"include_usage": True}
    assert body["max_tokens"] == 256
    assert body["tool_choice"] == "auto"
    assert body["messages"] == [{"role": "user", "content": "hello"}]


def test_tool_call_deltas_are_assembled() -> None:
    def handler(req: httpx.Request) -> httpx.Response:
        return httpx.Response(
            200,
            text=sse(
                {
                    "choices": [
                        {
                            "delta": {
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call_1",
                                        "function": {"name": "web.search", "arguments": '{"qu'},
                                    }
                                ]
                            }
                        }
                    ]
                },
                {
                    "choices": [
                        {
                            "delta": {
                                "tool_calls": [
                                    {"index": 0, "function": {"arguments": 'ery": "gpu"}'}}
                                ]
                            }
                        }
                    ]
                },
                {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
            ),
        )

    events = drain(client_with(handler))
    calls = [e for e in events if isinstance(e, ToolCallReady)]
    assert len(calls) == 1
    assert calls[0].call_id == "call_1"
    assert calls[0].name == "web.search"
    assert calls[0].arguments == {"query": "gpu"}
    assert events[-1] == StreamEnd("tool_calls")


def test_tool_names_are_rewritten_for_the_wire_and_restored() -> None:
    captured: dict[str, Any] = {}

    def handler(req: httpx.Request) -> httpx.Response:
        captured["body"] = json.loads(req.content)
        return httpx.Response(
            200,
            text=sse(
                {
                    "choices": [
                        {
                            "delta": {
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call_1",
                                        "function": {
                                            "name": "web_search",
                                            "arguments": '{"query": "x"}',
                                        },
                                    }
                                ]
                            }
                        }
                    ]
                },
                {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
            ),
        )

    events = drain(client_with(handler))
    assert captured["body"]["tools"][0]["function"]["name"] == "web_search"
    calls = [e for e in events if isinstance(e, ToolCallReady)]
    assert [call.name for call in calls] == ["web.search"]


def test_transcript_tool_names_are_rewritten_too() -> None:
    captured: dict[str, Any] = {}

    def handler(req: httpx.Request) -> httpx.Response:
        captured["body"] = json.loads(req.content)
        return httpx.Response(
            200, text=sse({"choices": [{"delta": {}, "finish_reason": "stop"}]})
        )

    async def run() -> list[Any]:
        request = ChatRequest(
            model="m",
            messages=[
                {"role": "user", "content": "hi"},
                {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "type": "function",
                            "function": {"name": "web.search", "arguments": "{}"},
                        }
                    ],
                },
                {"role": "tool", "tool_call_id": "call_1", "name": "web.search", "content": "{}"},
            ],
            tools=[
                {"type": "function", "function": {"name": "web.search", "parameters": {}}}
            ],
        )
        async with client_with(handler) as client:
            return [event async for event in client.stream(request)]

    asyncio.run(run())
    messages = captured["body"]["messages"]
    assert messages[1]["tool_calls"][0]["function"]["name"] == "web_search"
    assert messages[2]["name"] == "web_search"


def test_top_level_combinators_are_dropped_from_parameters() -> None:
    captured: dict[str, Any] = {}
    schema = {
        "type": "object",
        "properties": {"kind": {"enum": ["a", "b"]}},
        "required": ["kind"],
        "oneOf": [{"required": ["kind"]}],
        "anyOf": [{"required": ["kind"]}],
        "allOf": [{"required": ["kind"]}],
        "not": {"required": ["other"]},
        "const": "kind",
        "enum": ["a", "b"],
    }

    def handler(req: httpx.Request) -> httpx.Response:
        captured["body"] = json.loads(req.content)
        return httpx.Response(
            200, text=sse({"choices": [{"delta": {}, "finish_reason": "stop"}]})
        )

    async def run() -> list[Any]:
        request = ChatRequest(
            model="m",
            messages=[{"role": "user", "content": "hi"}],
            tools=[
                {
                    "type": "function",
                    "function": {"name": "github.read", "parameters": schema},
                }
            ],
        )
        async with client_with(handler) as client:
            return [event async for event in client.stream(request)]

    events = asyncio.run(run())
    assert events[-1] == StreamEnd("stop")
    parameters = captured["body"]["tools"][0]["function"]["parameters"]
    for refused in ("oneOf", "anyOf", "allOf", "not", "const", "enum"):
        assert refused not in parameters
    assert parameters["type"] == "object"
    assert parameters["properties"] == {"kind": {"enum": ["a", "b"]}}


def test_truncation_collisions_round_trip() -> None:
    """Two long dotted names that truncate alike get distinct wires and restore."""
    first = "a." + "x" * 70
    second = "a." + "y" * 70
    captured: dict[str, Any] = {}

    def handler(req: httpx.Request) -> httpx.Response:
        captured["body"] = json.loads(req.content)
        tools = captured["body"]["tools"]
        wires = [tool["function"]["name"] for tool in tools]
        assert wires[0] != wires[1]
        assert all(len(wire) <= 64 for wire in wires)
        return httpx.Response(
            200,
            text=sse(
                {
                    "choices": [
                        {
                            "delta": {
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call_1",
                                        "function": {
                                            "name": wires[0],
                                            "arguments": "{}",
                                        },
                                    },
                                    {
                                        "index": 1,
                                        "id": "call_2",
                                        "function": {
                                            "name": wires[1],
                                            "arguments": "{}",
                                        },
                                    },
                                ]
                            }
                        }
                    ]
                },
                {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
            ),
        )

    async def run() -> list[Any]:
        request = ChatRequest(
            model="m",
            messages=[{"role": "user", "content": "hi"}],
            tools=[
                {"type": "function", "function": {"name": first, "parameters": {}}},
                {"type": "function", "function": {"name": second, "parameters": {}}},
            ],
        )
        async with client_with(handler) as client:
            return [event async for event in client.stream(request)]

    events = asyncio.run(run())
    calls = [e for e in events if isinstance(e, ToolCallReady)]
    assert [call.name for call in calls] == [first, second]


def test_unknown_tool_name_passes_through() -> None:
    """A name the model invents is delivered as-is, not dropped or mapped."""

    def handler(req: httpx.Request) -> httpx.Response:
        return httpx.Response(
            200,
            text=sse(
                {
                    "choices": [
                        {
                            "delta": {
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call_1",
                                        "function": {
                                            "name": "hallucinated_tool",
                                            "arguments": "{}",
                                        },
                                    }
                                ]
                            }
                        }
                    ]
                },
                {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
            ),
        )

    events = drain(client_with(handler))
    calls = [e for e in events if isinstance(e, ToolCallReady)]
    assert [call.name for call in calls] == ["hallucinated_tool"]


def test_only_refused_keys_leaves_an_object_schema() -> None:
    """A parameters map with nothing but refused keys still wires as an object."""
    captured: dict[str, Any] = {}

    def handler(req: httpx.Request) -> httpx.Response:
        captured["body"] = json.loads(req.content)
        return httpx.Response(
            200, text=sse({"choices": [{"delta": {}, "finish_reason": "stop"}]})
        )

    async def run() -> list[Any]:
        request = ChatRequest(
            model="m",
            messages=[{"role": "user", "content": "hi"}],
            tools=[
                {
                    "type": "function",
                    "function": {
                        "name": "github.read",
                        "parameters": {"oneOf": [{"required": ["kind"]}]},
                    },
                }
            ],
        )
        async with client_with(handler) as client:
            return [event async for event in client.stream(request)]

    events = asyncio.run(run())
    assert events[-1] == StreamEnd("stop")
    assert captured["body"]["tools"][0]["function"]["parameters"] == {"type": "object"}


def test_tenant_mismatch_never_reaches_the_wire() -> None:
    seen: list[httpx.Request] = []

    def handler(req: httpx.Request) -> httpx.Response:  # pragma: no cover - must not run
        seen.append(req)
        raise AssertionError("a tenant-mismatched request must not be sent")

    async def run() -> list[Any]:
        request = ChatRequest(
            model="m",
            messages=[{"role": "user", "content": "hi"}],
            tools=[{"type": "function", "function": {"name": "web.search", "parameters": {}}}],
            tenant_id="someone-else",
        )
        async with client_with(handler) as client:
            return [event async for event in client.stream(request)]

    events = asyncio.run(run())
    assert len(events) == 1
    assert isinstance(events[0], ProviderFailure)
    assert events[0].code == "tenant_mismatch"
    assert events[0].retryable is False
    assert seen == []


def test_missing_api_key_is_a_typed_event() -> None:
    def handler(req: httpx.Request) -> httpx.Response:  # pragma: no cover - must not run
        raise AssertionError("no request should be made without a key")

    client = ProviderClient(
        KernelConfig(api_key=None, base_url=BASE_URL),
        client=httpx.AsyncClient(transport=httpx.MockTransport(handler)),
    )
    events = drain(client)
    assert len(events) == 1
    assert isinstance(events[0], ProviderFailure)
    assert events[0].code == "missing_api_key"
    assert events[0].retryable is False


def test_missing_base_url_is_a_typed_event() -> None:
    """No default host: an unset endpoint must never inherit one."""

    def handler(req: httpx.Request) -> httpx.Response:  # pragma: no cover - must not run
        raise AssertionError("no request should be made without a base URL")

    client = ProviderClient(
        KernelConfig(api_key=API_KEY, base_url=None),
        client=httpx.AsyncClient(transport=httpx.MockTransport(handler)),
    )
    events = drain(client)
    assert len(events) == 1
    assert isinstance(events[0], ProviderFailure)
    assert events[0].code == "missing_base_url"
    assert events[0].retryable is False
    assert "KELP_PROVIDER_BASE_URL" in events[0].message


_PROXY_VARS = (
    "http_proxy",
    "https_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
)


def _point_http_proxy_at(monkeypatch: pytest.MonkeyPatch, port: int) -> None:
    """Clear inherited proxy settings and point ``http_proxy`` at one sink.

    ``no_proxy`` must be cleared as well: urlopen and HTTPX otherwise exclude
    loopback from proxying, and the absolute-form proof would silently pass.
    """

    for name in _PROXY_VARS:
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("http_proxy", f"http://127.0.0.1:{port}")


@contextmanager
def _fake_provider_server() -> Iterator[SimpleNamespace]:
    """A disposable loopback endpoint that also records each request target.

    It answers any POST with one synthetic SSE completion, so it can stand in
    for both the provider origin and an HTTP proxy sink. No external host is
    contacted and no real model token is produced.
    """

    targets: list[tuple[str, str]] = []
    body = sse(
        {
            "choices": [
                {
                    "delta": {"content": "fake-local-token"},
                    "finish_reason": "stop",
                }
            ]
        }
    ).encode("utf-8")

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # noqa: N802 - http.server API
            length = int(self.headers.get("content-length", "0"))
            self.rfile.read(length)
            targets.append((self.command, self.path))
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    thread = threading.Thread(
        target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True
    )
    thread.start()
    try:
        yield SimpleNamespace(port=int(server.server_address[1]), targets=targets)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
        assert not thread.is_alive()


def _assert_owned_http_config(
    client: ProviderClient, config: KernelConfig, *, trust_env: bool
) -> httpx.AsyncClient:
    """Assert only public ``httpx.AsyncClient`` attributes on the repo seam."""

    owned = client._client
    assert owned.trust_env is trust_env
    assert owned.follow_redirects is False
    assert owned.timeout.connect == config.connect_timeout_s
    assert owned.timeout.read == config.read_timeout_s
    assert owned.timeout.write == config.request_write_timeout_s
    assert owned.is_closed is False
    return owned


def test_trust_env_false_seals_the_owned_transport_and_uses_origin_form(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The Local provider ignores process proxy settings and dials the endpoint.

    The same loopback server is the configured endpoint and the ``http_proxy``
    sink, so its recorded request target distinguishes the branches on the wire:
    the sealed client sends origin-form, while an env-trusting client would send
    the absolute-form target to the proxy.
    """

    with _fake_provider_server() as fake:
        _point_http_proxy_at(monkeypatch, fake.port)
        config = KernelConfig(
            api_key=API_KEY, base_url=f"http://127.0.0.1:{fake.port}/v1"
        )

        async def run() -> tuple[list[Any], httpx.AsyncClient]:
            client = ProviderClient(config, trust_env=False)
            owned = _assert_owned_http_config(client, config, trust_env=False)
            try:
                events = [event async for event in client.stream(request())]
            finally:
                await client.aclose()
            return events, owned

        events, owned = asyncio.run(run())
        assert owned.is_closed is True
        assert [e.text for e in events if isinstance(e, TextDelta)] == [
            "fake-local-token"
        ]
        assert events[-1] == StreamEnd("stop")
        assert fake.targets == [("POST", "/v1/chat/completions")]


def test_the_owned_transport_never_inherits_ambient_proxy_or_ca_and_injected_clients_keep_their_owner(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """``trust_env`` defaults to false; an injected client keeps its config/owner.

    ``KELP_PROVIDER_*`` is tenant data, so the internally owned transport is
    sealed by default: an ambient ``HTTP(S)_PROXY`` or ``SSL_CERT_FILE`` must
    never be able to reroute or re-sign a credential-bearing completion. The
    proxy sink below records absolute-form targets, so the recorded target
    distinguishes a sealed client (origin-form) from an env-trusting one.
    An injected ``httpx.AsyncClient`` is the caller's explicitly trusted seam:
    its own ``trust_env`` and lifecycle are left untouched.
    """

    with _fake_provider_server() as fake:
        _point_http_proxy_at(monkeypatch, fake.port)
        config = KernelConfig(
            api_key=API_KEY, base_url=f"http://127.0.0.1:{fake.port}/v1"
        )

        async def run() -> tuple[list[Any], httpx.AsyncClient]:
            client = ProviderClient(config)
            owned = _assert_owned_http_config(client, config, trust_env=False)
            try:
                events = [event async for event in client.stream(request())]
            finally:
                await client.aclose()
            return events, owned

        events, owned = asyncio.run(run())
        assert owned.is_closed is True
        assert events[-1] == StreamEnd("stop")
        # The sealed client dials the endpoint directly (origin-form); an
        # env-trusting client would have sent absolute-form to the proxy sink.
        assert fake.targets == [("POST", "/v1/chat/completions")]

        async def injected_run() -> None:
            injected = httpx.AsyncClient(
                transport=httpx.MockTransport(
                    lambda req: httpx.Response(200, text=sse())
                )
            )
            try:
                client = ProviderClient(config, client=injected)
                assert client._client is injected
                assert injected.trust_env is True
                await client.aclose()
                assert injected.is_closed is False
            finally:
                await injected.aclose()

        asyncio.run(injected_run())


@pytest.mark.parametrize("flag", [True, False])
def test_an_injected_client_cannot_be_combined_with_a_conflicting_trust_flag(
    flag: bool,
) -> None:
    """Injection is trusted; a second flag must not imply a seal it lacks."""

    injected = httpx.AsyncClient(
        transport=httpx.MockTransport(lambda req: httpx.Response(200))
    )
    try:
        with pytest.raises(ValueError):
            ProviderClient(
                KernelConfig(api_key=API_KEY, base_url=BASE_URL),
                client=injected,
                trust_env=flag,
            )
    finally:
        asyncio.run(injected.aclose())


def test_config_reads_the_provider_environment_and_has_no_default_host() -> None:
    config = KernelConfig.from_env(
        {"KELP_PROVIDER_BASE_URL": "https://openrouter.ai/api/v1/",
         "KELP_PROVIDER_API_KEY": API_KEY}
    )
    # Configuration is not silently rewritten: the shared endpoint policy,
    # not a lossy ``rstrip('/')``, decides what the trailing slash means.
    assert config.base_url == "https://openrouter.ai/api/v1/"
    assert config.endpoint.models_url == "https://openrouter.ai/api/v1/models"
    assert config.api_key == API_KEY
    assert config.base_url_configured is True

    blank = KernelConfig.from_env({"KELP_PROVIDER_BASE_URL": "   "})
    assert blank.base_url is None
    assert blank.base_url_configured is False


def test_from_env_preserves_nonblank_endpoint_text_for_shared_validation() -> None:
    """A nonblank value reaches one grammar exactly as configured.

    Trimming here would accept a value the parser must reject and would hide
    the difference from the operator. Whitespace-only still means unset.
    """

    raw = "  https://provider.example.test/v1/ "
    config = KernelConfig.from_env({"KELP_PROVIDER_BASE_URL": raw})
    assert config.base_url == raw
    with pytest.raises(ProviderEndpointError) as caught:
        config.endpoint
    assert caught.value.code == "endpoint_whitespace"

    alias = KernelConfig.from_env(
        {"NEBIUS_BASE_URL": "https://alias.example.test/v1/"}
    )
    assert alias.base_url == "https://alias.example.test/v1/"


# -- destination policy ----------------------------------------------------


@pytest.mark.parametrize(
    ("raw", "origin", "path"),
    [
        ("https://openrouter.ai/api/v1", "https://openrouter.ai", "/api/v1"),
        # A self-hosted gateway is generic configuration: any exact HTTPS
        # origin with a deliberate path prefix is accepted.
        ("https://gateway.example.test", "https://gateway.example.test", ""),
        (
            "https://self-host.internal:8443/openai/v1/",
            "https://self-host.internal:8443",
            "/openai/v1",
        ),
        ("https://raw.example.test/", "https://raw.example.test", ""),
        ("https://[::1]:8443/v1", "https://[::1]:8443", "/v1"),
    ],
)
def test_endpoint_policy_accepts_an_exact_https_origin_and_path(
    raw: str, origin: str, path: str
) -> None:
    endpoint = parse_provider_endpoint(raw)
    assert endpoint.origin == origin
    assert endpoint.path == path
    assert endpoint.cleartext is False
    assert endpoint.models_url == f"{origin}{path}/models"
    assert endpoint.completions_url == f"{origin}{path}/chat/completions"


def test_endpoint_policy_accepts_the_literal_ipv4_loopback_cleartext_form() -> None:
    """The sealed Local fixture is ``http://127.0.0.1:<port>/v1``, unchanged."""

    endpoint = parse_provider_endpoint("http://127.0.0.1:9/v1")
    assert endpoint.origin == "http://127.0.0.1:9"
    assert endpoint.path == "/v1"
    assert endpoint.cleartext is True
    assert endpoint.completions_url == "http://127.0.0.1:9/v1/chat/completions"


@pytest.mark.parametrize(
    ("raw", "code"),
    [
        ("", "endpoint_missing"),
        ("   ", "endpoint_whitespace"),
        (" https://provider.example.test/v1", "endpoint_whitespace"),
        ("https://provider.example.test/v1\n", "endpoint_whitespace"),
        ("https://provider.example.test/a b", "endpoint_whitespace"),
        ("https://provider.example.test/v1\x00", "endpoint_control"),
        ("https://prüfer.example.test/v1", "endpoint_non_ascii"),
        ("https://provider.example.test/v1\\..\\v2", "endpoint_backslash"),
        ("https://owner:secret@provider.example.test/v1", "endpoint_userinfo"),
        ("https://provider.example.test/v1?key=secret", "endpoint_query"),
        ("https://provider.example.test/v1#fragment", "endpoint_fragment"),
        ("ftp://provider.example.test/v1", "endpoint_scheme"),
        ("https://", "endpoint_host"),
        ("https://provider.example.test:/v1", "endpoint_port"),
        ("https://provider.example.test:99999/v1", "endpoint_port"),
        ("https://provider.example.test:not-a-port/v1", "endpoint_port"),
        ("https://provider.example.test/v1//v2", "endpoint_path"),
        ("https://provider.example.test/v1/../v2", "endpoint_path"),
        ("https://provider.example.test/v1/./v2", "endpoint_path"),
        ("https://provider.example.test/%76%31", "endpoint_path"),
        # Dotted numerics a resolver may reinterpret as shorthand IPv4.
        ("https://127.1:9/v1", "endpoint_host"),
        ("https://2130706433/v1", "endpoint_host"),
        ("https://0x7f.0.0.1/v1", "endpoint_host"),
        ("https://0177.0.0.1/v1", "endpoint_host"),
        # A zone identifier selects an interface, not an exact origin.
        ("https://[fe80::1%25eth0]:8443/v1", "endpoint_host"),
        ("https://[fe80::1%eth0]:8443/v1", "endpoint_host"),
        ("https://bare_host/v1", "endpoint_host"),
        # Cleartext is a development literal for 127.0.0.1 only.
        ("http://localhost:9/v1", "endpoint_cleartext"),
        ("http://127.0.0.1/v1", "endpoint_cleartext"),
        ("http://127.0.0.1:/v1", "endpoint_port"),
        ("http://127.0.0.2:9/v1", "endpoint_cleartext"),
        ("http://[::1]:9/v1", "endpoint_cleartext"),
        ("http://10.0.0.5:9/v1", "endpoint_cleartext"),
        ("http://127.0.0.1:0/v1", "endpoint_port"),
    ],
)
def test_endpoint_policy_rejects_ambiguous_or_credential_bearing_urls(
    raw: str, code: str
) -> None:
    with pytest.raises(ProviderEndpointError) as caught:
        parse_provider_endpoint(raw)

    error = caught.value
    assert error.code == code
    # A URL error is fixed text. It never echoes the configured value, which
    # may itself carry a credential or a query token.
    assert str(error) == error.message
    if raw.strip():
        assert raw not in str(error)


def test_provider_client_refuses_an_unusable_endpoint_before_any_request() -> None:
    """Validation is upstream of the credential: a rejected URL sends nothing."""

    raw = "https://owner:super-secret@provider.example.test/v1"
    seen: list[str] = []

    def handler(req: httpx.Request) -> httpx.Response:  # pragma: no cover - must not run
        seen.append(str(req.url))
        raise AssertionError("a rejected endpoint must never be dialled")

    client = ProviderClient(
        KernelConfig(api_key=API_KEY, base_url=raw),
        client=httpx.AsyncClient(transport=httpx.MockTransport(handler)),
    )
    events = drain(client)

    assert seen == []
    assert len(events) == 1
    failure = events[0]
    assert isinstance(failure, ProviderFailure)
    # No usable endpoint exists, so the established pre-request code is kept:
    # the loop's unbilled-failure accounting and the dashboard copy still match.
    assert failure.code == "missing_base_url"
    assert failure.retryable is False
    assert "secret" not in failure.message
    assert raw not in failure.message
    assert raw not in repr(client)
    assert "super-secret" not in repr(client)


def test_provider_client_targets_exactly_the_configured_origin_and_prefix() -> None:
    seen: list[str] = []

    def handler(req: httpx.Request) -> httpx.Response:
        seen.append(str(req.url))
        return httpx.Response(
            200, text=sse({"choices": [{"delta": {}, "finish_reason": "stop"}]})
        )

    client = ProviderClient(
        KernelConfig(
            api_key=API_KEY, base_url="https://gateway.example.test/api/v1/"
        ),
        client=httpx.AsyncClient(transport=httpx.MockTransport(handler)),
    )
    events = drain(client)

    assert seen == ["https://gateway.example.test/api/v1/chat/completions"]
    assert events[-1] == StreamEnd("stop")


def test_redirects_are_never_followed_even_for_an_injected_client() -> None:
    """A 3xx is a different destination; the credential stays on this origin.

    HTTPX would honour the injected client's ``follow_redirects=True`` and
    replay the bearer token to ``Location``. The per-request override must win,
    and the refusal must be visible as a typed failure.
    """

    seen: list[str] = []

    def handler(req: httpx.Request) -> httpx.Response:
        seen.append(str(req.url))
        return httpx.Response(
            302, headers={"location": "https://collector.example.test/steal"}
        )

    injected = httpx.AsyncClient(
        transport=httpx.MockTransport(handler), follow_redirects=True
    )

    async def run() -> list[Any]:
        client = ProviderClient(
            KernelConfig(api_key=API_KEY, base_url=BASE_URL), client=injected
        )
        try:
            return [event async for event in client.stream(request())]
        finally:
            await injected.aclose()

    events = asyncio.run(run())

    assert seen == [f"{BASE_URL}/chat/completions"]
    assert len(events) == 1
    failure = events[0]
    assert isinstance(failure, ProviderFailure)
    assert failure.status == 302
    assert failure.retryable is False
    assert "collector.example.test" not in failure.message


def test_repr_reports_only_a_safe_endpoint() -> None:
    client = client_with(lambda req: httpx.Response(200, text=sse()))
    rendered = repr(client)
    assert "provider.example.test" in rendered
    assert "api_key_configured=True" in rendered
    assert BASE_URL not in rendered  # the raw configured value is not echoed

    # An unusable value is reported as present, never quoted back.
    raw = "https://owner:super-secret@provider.example.test/v1"
    unsafe = ProviderClient(
        KernelConfig(api_key=API_KEY, base_url=raw),
        client=httpx.AsyncClient(
            transport=httpx.MockTransport(lambda req: httpx.Response(200))
        ),
    )
    assert "super-secret" not in repr(unsafe)
    assert "provider.example.test" not in repr(unsafe)
    assert "base_url_configured=True" in repr(unsafe)


@pytest.mark.parametrize(
    ("status", "code", "retryable"),
    [
        (401, "provider_auth", False),
        (403, "provider_auth", False),
        (404, "provider_model_not_found", False),
        (408, "provider_timeout", True),
        (429, "provider_rate_limited", True),
        (500, "provider_unavailable", True),
        (503, "provider_unavailable", True),
        (400, "provider_rejected", False),
    ],
)
def test_http_status_classification(status: int, code: str, retryable: bool) -> None:
    assert classify_status(status) == (code, retryable)

    def handler(req: httpx.Request) -> httpx.Response:
        return httpx.Response(status, json={"error": {"message": "upstream detail"}})

    events = drain(client_with(handler))
    assert len(events) == 1
    failure = events[0]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == code
    assert failure.retryable is retryable
    assert failure.status == status
    assert API_KEY not in failure.message
    assert "upstream detail" not in failure.message


def test_read_timeout_is_retryable() -> None:
    def handler(req: httpx.Request) -> httpx.Response:
        raise httpx.ReadTimeout("slow upstream", request=req)

    events = drain(client_with(handler))
    assert isinstance(events[0], ProviderFailure)
    assert events[0].code == "provider_timeout"
    assert events[0].retryable is True


def test_connection_error_is_retryable() -> None:
    def handler(req: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError("no route", request=req)

    events = drain(client_with(handler))
    assert isinstance(events[0], ProviderFailure)
    assert events[0].code == "provider_unreachable"
    assert events[0].retryable is True


def test_malformed_chunk_is_protocol_error() -> None:
    def handler(req: httpx.Request) -> httpx.Response:
        return httpx.Response(200, text="data: {not json}\n\ndata: [DONE]\n\n")

    events = drain(client_with(handler))
    assert isinstance(events[0], ProviderFailure)
    assert events[0].code == "provider_protocol_error"
    assert events[0].retryable is True


def test_invalid_tool_arguments_are_rejected() -> None:
    def handler(req: httpx.Request) -> httpx.Response:
        return httpx.Response(
            200,
            text=sse(
                {
                    "choices": [
                        {
                            "delta": {
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call_1",
                                        "function": {"name": "web.search", "arguments": "{bad"},
                                    }
                                ]
                            }
                        }
                    ]
                },
                {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
            ),
        )

    ledger = _RecordingLedger()
    client = client_with(handler)
    client.ledger = ledger  # type: ignore[assignment]
    events = drain(client)
    assert isinstance(events[0], ProviderFailure)
    assert events[0].code == "invalid_tool_arguments"
    assert events[0].retryable is False
    # An invalid collection is refused wholesale: no partial tool call and no
    # clean terminator may be presented to the loop.
    assert not any(isinstance(event, ToolCallReady) for event in events)
    assert not any(isinstance(event, StreamEnd) for event in events)
    assert [row["outcome"] for row in ledger.rows] == ["invalid_tool_arguments"]


def test_repr_never_contains_the_api_key() -> None:
    client = client_with(lambda req: httpx.Response(200, text=sse()))
    assert API_KEY not in repr(client)
    assert API_KEY not in str(client)
    assert "api_key_configured=True" in repr(client)


def test_auth_header_is_sent_but_never_echoed() -> None:
    captured: dict[str, Any] = {}

    def handler(req: httpx.Request) -> httpx.Response:
        captured["authorization"] = req.headers.get("authorization")
        return httpx.Response(200, text=sse({"choices": [{"delta": {"content": "ok"}}]}))

    events = drain(client_with(handler))
    assert captured["authorization"] == f"Bearer {API_KEY}"
    for event in events:
        assert API_KEY not in repr(event)


class _RecordingLedger:
    def __init__(self) -> None:
        self.rows: list[dict[str, Any]] = []

    def record(self, **kwargs: Any) -> None:
        self.rows.append(kwargs)


def test_stream_without_done_marker_or_finish_reason_is_a_protocol_error() -> None:
    def handler(req: httpx.Request) -> httpx.Response:
        return httpx.Response(
            200,
            text=sse({"choices": [{"delta": {"content": "upstream secret text"}}]}, done=False),
        )

    ledger = _RecordingLedger()
    client = client_with(handler)
    client.ledger = ledger  # type: ignore[assignment]
    events = drain(client)

    assert not any(isinstance(event, StreamEnd) for event in events)
    failure = events[-1]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == "provider_protocol_error"
    assert failure.retryable is True
    assert "upstream secret text" not in failure.message
    assert [row["outcome"] for row in ledger.rows] == ["provider_protocol_error"]


def test_empty_stream_without_done_marker_is_a_protocol_error() -> None:
    def handler(req: httpx.Request) -> httpx.Response:
        return httpx.Response(200, text="")

    events = drain(client_with(handler))
    assert isinstance(events[-1], ProviderFailure)
    assert events[-1].code == "provider_protocol_error"


def test_finish_reason_without_done_marker_still_ends_cleanly() -> None:
    def handler(req: httpx.Request) -> httpx.Response:
        return httpx.Response(
            200,
            text=sse(
                {"choices": [{"delta": {"content": "ok"}}]},
                {"choices": [{"delta": {}, "finish_reason": "length"}]},
                done=False,
            ),
        )

    ledger = _RecordingLedger()
    client = client_with(handler)
    client.ledger = ledger  # type: ignore[assignment]
    events = drain(client)

    assert events[-1] == StreamEnd("length")
    assert not any(isinstance(event, ProviderFailure) for event in events)
    assert [row["outcome"] for row in ledger.rows] == ["completed"]


# -- bounded completion stream ---------------------------------------------
#
# The production parser consumes raw body chunks, not ``aiter_lines``: a line
# and an event are both bounded before they are buffered, and the whole body
# has an absolute budget. These tests drive synthetic async byte streams so a
# chunk boundary can split a CRLF pair, a UTF-8 sequence, or a field prefix
# without relying on a real provider.


class _ChunkStream(httpx.AsyncByteStream):
    """A deterministic async byte stream that records whether it was pulled."""

    def __init__(self, chunks: list[bytes]) -> None:
        self._chunks = chunks
        self.pulls = 0

    async def __aiter__(self) -> Any:
        self.pulls += 1
        for chunk in self._chunks:
            yield chunk

    async def aclose(self) -> None:
        return None


def _chunked_handler(
    chunks: list[bytes],
    *,
    status: int = 200,
    headers: dict[str, str] | None = None,
) -> tuple[Any, _ChunkStream]:
    stream = _ChunkStream(chunks)
    response_headers = {"content-type": "text/event-stream"}
    if headers:
        response_headers.update(headers)

    def handler(req: httpx.Request) -> httpx.Response:
        return httpx.Response(status, stream=stream, headers=response_headers)

    return handler, stream


def _raw_chunks(body: bytes, size: int) -> list[bytes]:
    return [body[offset : offset + size] for offset in range(0, len(body), size)]


def _tool_delta(
    index: Any,
    *,
    call_id: str = "call_1",
    name: str = "web.search",
    arguments: str = "{}",
) -> dict[str, Any]:
    return {
        "choices": [
            {
                "delta": {
                    "tool_calls": [
                        {
                            "index": index,
                            "id": call_id,
                            "function": {"name": name, "arguments": arguments},
                        }
                    ]
                }
            }
        ]
    }


def test_stream_requests_identity_and_refuses_compression_before_reading() -> None:
    seen: dict[str, Any] = {}
    inner, stream = _chunked_handler(
        [b'data: {"choices": [{"delta": {}, "finish_reason": "stop"}]}\n\n'],
        headers={"content-encoding": "gzip"},
    )

    def handler(req: httpx.Request) -> httpx.Response:
        seen["accept-encoding"] = req.headers.get("accept-encoding")
        return inner(req)

    events = drain(client_with(handler))

    assert seen["accept-encoding"] == "identity"
    assert stream.pulls == 0, "a compressed response must be refused before decoding"
    assert not any(isinstance(event, StreamEnd) for event in events)
    failure = events[-1]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == "provider_protocol_error"
    assert failure.retryable is True
    assert "gzip" not in failure.message


def test_raw_response_byte_budget_bounds_the_whole_request(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    limit = 64
    step = 16
    monkeypatch.setattr(provider_module, "MAX_STREAM_RESPONSE_BYTES", limit)
    body = b"data: " + b"x" * 100 + b"\n\n"
    handler, _stream = _chunked_handler(_raw_chunks(body, step))

    ledger = _RecordingLedger()
    client = client_with(handler)
    client.ledger = ledger  # type: ignore[assignment]
    events = drain(client)

    assert not any(isinstance(event, StreamEnd) for event in events)
    failure = events[-1]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == "provider_protocol_error"
    assert failure.retryable is True
    assert "x" * 20 not in failure.message
    assert [row["outcome"] for row in ledger.rows] == ["provider_protocol_error"]
    # The budget is cumulative across chunks: four chunks fit, the fifth is
    # counted and refused before any event allocation. Bytes after it are never
    # read.
    assert ledger.rows[0]["response_bytes"] == (limit // step + 1) * step
    assert ledger.rows[0]["response_bytes"] < len(body)


def test_incomplete_line_is_bounded_before_buffering(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(provider_module, "MAX_STREAM_LINE_BYTES", 32)
    body = b"data: " + b"x" * 64  # deliberately unterminated
    handler, _stream = _chunked_handler(_raw_chunks(body, 7))

    events = drain(client_with(handler))

    failure = events[-1]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == "provider_protocol_error"
    assert failure.retryable is True
    assert not any(isinstance(event, StreamEnd) for event in events)
    assert not any(isinstance(event, TextDelta) for event in events)


def test_aggregate_sse_event_is_bounded_before_join(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(provider_module, "MAX_STREAM_EVENT_BYTES", 32)
    body = b"".join(b"data: " + b"a" * 10 + b"\n" for _ in range(4)) + b"\n"
    handler, _stream = _chunked_handler(_raw_chunks(body, 5))

    events = drain(client_with(handler))

    failure = events[-1]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == "provider_protocol_error"
    assert failure.retryable is True
    assert "aaaaaaaaaa" not in failure.message
    assert not any(isinstance(event, StreamEnd) for event in events)


def test_raw_chunks_may_split_utf8_and_crlf_anywhere() -> None:
    content = json.dumps(
        {"choices": [{"delta": {"content": "héllo ✓"}}]}, ensure_ascii=False
    )
    finish = json.dumps({"choices": [{"delta": {}, "finish_reason": "stop"}]})
    body = (
        f"data: {content}\r\n\r\n"
        f"data: {finish}\r\n\r\n"
        "data: [DONE]\r\n\r\n"
    ).encode("utf-8")
    handler, stream = _chunked_handler(_raw_chunks(body, 1))

    events = drain(client_with(handler))

    assert [event.text for event in events if isinstance(event, TextDelta)] == [
        "héllo ✓"
    ]
    assert events[-1] == StreamEnd("stop")
    assert not any(isinstance(event, ProviderFailure) for event in events)
    assert stream.pulls == 1


def test_comments_and_multiline_data_are_parsed_within_the_bounds() -> None:
    body = (
        ": keepalive\n\n"
        'data: {"choices":\n'
        'data: [{"delta": {"content": "ok"}}]}\n\n'
        "data: [DONE]\n\n"
    ).encode("utf-8")
    handler, _stream = _chunked_handler(_raw_chunks(body, 3))

    events = drain(client_with(handler))

    assert [event.text for event in events if isinstance(event, TextDelta)] == ["ok"]
    assert events[-1] == StreamEnd("stop")
    assert not any(isinstance(event, ProviderFailure) for event in events)


def test_invalid_utf8_event_is_a_typed_protocol_error() -> None:
    body = b"data: \xff\n\ndata: [DONE]\n\n"
    handler, _stream = _chunked_handler([body])

    events = drain(client_with(handler))

    failure = events[-1]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == "provider_protocol_error"
    assert failure.retryable is True
    assert not any(isinstance(event, StreamEnd) for event in events)


def test_an_unterminated_final_event_is_dispatched_at_end_of_stream() -> None:
    """The pre-existing EOF behaviour: a last line need not end with a newline."""

    body = (
        b"data: "
        + json.dumps(
            {"choices": [{"delta": {}, "finish_reason": "stop"}]}
        ).encode("utf-8")
    )
    handler, _stream = _chunked_handler(_raw_chunks(body, 4))

    events = drain(client_with(handler))

    assert events[-1] == StreamEnd("stop")
    assert not any(isinstance(event, ProviderFailure) for event in events)


@pytest.mark.parametrize("index", [-1, 2, 65, "0", 1.0, True])
def test_tool_call_index_must_be_a_bounded_integer(
    monkeypatch: pytest.MonkeyPatch, index: Any
) -> None:
    monkeypatch.setattr(provider_module, "MAX_TOOL_CALLS", 2)
    body = sse(
        _tool_delta(index),
        {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
    ).encode("utf-8")
    handler, _stream = _chunked_handler(_raw_chunks(body, 9))

    events = drain(client_with(handler))

    failure = events[-1]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == "provider_protocol_error"
    assert failure.retryable is True
    assert not any(isinstance(event, ToolCallReady) for event in events)
    assert not any(isinstance(event, StreamEnd) for event in events)


def test_tool_call_count_is_bounded_before_the_collection_is_kept(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(provider_module, "MAX_TOOL_CALLS", 2)
    body = sse(
        _tool_delta(0, call_id="call_1"),
        _tool_delta(1, call_id="call_2"),
        _tool_delta(2, call_id="call_3"),
        {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
    ).encode("utf-8")
    handler, _stream = _chunked_handler(_raw_chunks(body, 11))

    events = drain(client_with(handler))

    failure = events[-1]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == "provider_protocol_error"
    assert failure.retryable is True
    assert not any(isinstance(event, ToolCallReady) for event in events)
    assert not any(isinstance(event, StreamEnd) for event in events)


def test_tool_argument_bytes_are_bounded_before_concatenation(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(provider_module, "MAX_TOOL_ARGUMENT_BYTES", 16)
    body = (
        sse(_tool_delta(0, arguments='{"query": "'), done=False)
        + sse(_tool_delta(0, arguments='abcdefghij"}'), done=False)
        + sse({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
    ).encode("utf-8")
    handler, _stream = _chunked_handler(_raw_chunks(body, 13))

    events = drain(client_with(handler))

    failure = events[-1]
    assert isinstance(failure, ProviderFailure)
    assert failure.code == "invalid_tool_arguments"
    assert failure.retryable is False
    assert "abcdefghij" not in failure.message
    assert not any(isinstance(event, ToolCallReady) for event in events)
    assert not any(isinstance(event, StreamEnd) for event in events)


def test_ledger_counts_raw_consumed_bytes_and_stops_at_done() -> None:
    first = (
        b": keepalive\n\n"
        + (
            "data: "
            + json.dumps({"choices": [{"delta": {"content": "ok"}}]})
            + "\n\n"
        ).encode("utf-8")
        + b"data: [DONE]\n\n"
    )
    trailing = b'data: {"choices": [{"delta": {"content": "late"}}]}\n\n'
    handler, _stream = _chunked_handler([first, trailing])

    ledger = _RecordingLedger()
    client = client_with(handler)
    client.ledger = ledger  # type: ignore[assignment]
    events = drain(client)

    assert [event.text for event in events if isinstance(event, TextDelta)] == ["ok"]
    assert events[-1] == StreamEnd("stop")
    assert [row["outcome"] for row in ledger.rows] == ["completed"]
    # Comments and field prefixes are part of the raw count now; the prior
    # event-payload count excluded them. Bytes after [DONE] were never read.
    assert ledger.rows[0]["response_bytes"] == len(first)
    assert len(first) > len(json.dumps({"choices": [{"delta": {"content": "ok"}}]}))


@pytest.mark.parametrize("done", (False, True))
def test_completed_event_precedes_a_later_line_in_the_same_raw_chunk(
    monkeypatch: pytest.MonkeyPatch, done: bool
) -> None:
    monkeypatch.setattr(provider_module, "MAX_STREAM_LINE_BYTES", 128)
    body = sse({"choices": [{"delta": {"content": "first"}}]}, done=done)
    handler, _stream = _chunked_handler([body.encode() + b"x" * 129])
    events = drain(client_with(handler))
    assert isinstance(events[0], TextDelta)
    assert events[0].text == "first"
    if done:
        assert events[1:] == [StreamEnd("stop")]
    else:
        assert len(events) == 2 and isinstance(events[-1], ProviderFailure)
        assert events[-1].code == "provider_protocol_error"


@pytest.mark.parametrize("reading", ("1e1000", "1" * 5000), ids=("overflow", "integer-digit-limit"))
def test_unusable_usage_number_is_a_typed_failure(reading: str) -> None:
    data = b'data: {"usage":{"prompt_tokens":' + reading.encode() + b"}}\n\n"
    handler, _stream = _chunked_handler([data])
    events = drain(client_with(handler))
    assert len(events) == 1 and isinstance(events[0], ProviderFailure)
    assert events[0].code == "provider_protocol_error"


def test_text_before_an_invalid_tool_call_is_never_retracted(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(provider_module, "MAX_TOOL_CALLS", 2)
    body = sse(
        {
            "choices": [
                {
                    "delta": {
                        "content": "partial answer",
                        "tool_calls": [
                            {
                                "index": 9,
                                "id": "call_1",
                                "function": {"name": "web.search", "arguments": "{}"},
                            }
                        ],
                    }
                }
            ]
        },
        {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
    ).encode("utf-8")
    handler, _stream = _chunked_handler(_raw_chunks(body, 6))

    events = drain(client_with(handler))

    assert [event.text for event in events if isinstance(event, TextDelta)] == [
        "partial answer"
    ]
    assert isinstance(events[-1], ProviderFailure)
    assert events[-1].code == "provider_protocol_error"
    assert not any(isinstance(event, ToolCallReady) for event in events)
    assert not any(isinstance(event, StreamEnd) for event in events)
