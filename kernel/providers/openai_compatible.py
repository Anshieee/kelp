"""OpenAI-compatible chat completions provider.

The endpoint is required configuration (``KELP_PROVIDER_BASE_URL``): there is no
default host, so no transcript can be sent anywhere the operator did not name.

Design rules:

- The client yields typed events instead of raising; the loop turns them into
  user-visible error events. Network errors never escape as exceptions.
- Streaming tool calls are assembled from deltas and yielded once, with parsed
  JSON arguments.
- The API key is never included in an exception, event, or ``repr``.
- ``ChatRequest.tenant_id`` must equal the tenant this client is bound to, and
  it is never written into the request body.
- The destination is the one policy in :mod:`kernel.provider_endpoint`: the
  configured HTTPS origin plus a deliberate path prefix, or the literal IPv4
  loopback cleartext development endpoint. A value that fails that policy is a
  typed ``missing_base_url`` failure before any header is built, and the raw
  configured URL never appears in an event or ``repr``.
- Redirects are refused per request, so even an injected client configured with
  ``follow_redirects=True`` cannot replay the bearer token to another origin.
  The internally owned client also defaults to ``trust_env=False``: ambient
  ``HTTP(S)_PROXY``/``SSL_CERT_FILE`` settings never reroute or re-sign a
  credential-bearing completion. An injected client is the caller's explicitly
  trusted seam and keeps its own transport configuration and lifecycle;
  combining it with ``trust_env`` is refused rather than letting the flag
  imply a sealing the injected transport does not have.
- Tool names are rewritten onto the provider's function-name alphabet
  (``^[a-zA-Z0-9_-]{1,64}$``) and restored before events reach the loop, so a
  skill keeps its dotted name whatever the endpoint accepts.
- The completion body is parsed from raw response chunks, never
  ``aiter_lines()``. Every request has an absolute raw-byte budget, and a single
  incomplete line or aggregate SSE event is bounded before it is appended to a
  buffer or handed to ``json.loads``. A stream that breaks a bound is refused as
  a typed failure without a clean ``StreamEnd`` or a partially emitted tool call.
- ``Accept-Encoding: identity`` is requested and any response that still
  declares a compressed body is refused before decoding. The client does not
  own an unbounded decompression path.
"""

from __future__ import annotations

import hashlib
import json
import re
import urllib.parse
from contextlib import aclosing
from dataclasses import dataclass, field, replace
from typing import Any, AsyncGenerator, AsyncIterator, Iterator, Mapping

import httpx

from openshell.egress_ledger import EgressLedger, recipient_for_host

from ..config import KernelConfig
from ..provider_endpoint import (
    ProviderEndpoint,
    ProviderEndpointError,
    parse_provider_endpoint,
)
from .base import (
    OWNER_TENANT_ID,
    ChatRequest,
    ProviderEvent,
    ProviderFailure,
    StreamEnd,
    TextDelta,
    ToolCallReady,
    UsageReport,
    classify_status,
    tenant_failure,
)

__all__ = ["OpenAICompatibleClient"]


_FAILURE_MESSAGES = {
    "provider_auth": "The model provider rejected the API key (HTTP {status}).",
    "provider_model_not_found": "The model provider does not expose this model (HTTP 404).",
    "provider_timeout": "The model provider timed out (HTTP {status}).",
    "provider_rate_limited": "The model provider rate-limited the request (HTTP 429); retry after a pause.",
    "provider_unavailable": "The model provider is unavailable (HTTP {status}); retry is safe.",
    "provider_rejected": "The model provider rejected the request (HTTP {status}).",
    "provider_error": "The model provider returned an unexpected status (HTTP {status}).",
}


def _status_failure(status: int) -> ProviderFailure:
    code, retryable = classify_status(status)
    message = _FAILURE_MESSAGES.get(
        code, "The model provider request failed (HTTP {status})."
    )
    return ProviderFailure(code, message.format(status=status), retryable, status)


#: Absolute cap on raw response-body bytes consumed for one completion. The
#: budget covers every byte the transport yields, including comments, blank
#: separator lines, and SSE field prefixes; it is not a decoded-payload count.
MAX_STREAM_RESPONSE_BYTES = 8 * 1024 * 1024
#: Cap on one incomplete SSE line before it is appended to the line buffer. A
#: line has to be buffered to find its terminator, so this is checked per byte
#: rather than after the fact.
MAX_STREAM_LINE_BYTES = 512 * 1024
#: Cap on the aggregate ``data:`` payload of one SSE event. Checked before each
#: line is retained and before the lines are joined or parsed as JSON.
MAX_STREAM_EVENT_BYTES = 512 * 1024
#: Cap on distinct tool calls accepted from one stream. The agent loop still
#: applies its own stricter tool budget; this only bounds provider assembly.
MAX_TOOL_CALLS = 64
#: Cap on decoded argument bytes accumulated for one tool call, checked per
#: delta before the string is extended.
MAX_TOOL_ARGUMENT_BYTES = 512 * 1024
#: Slice size for a response body a transport already buffered (for example an
#: injected ``httpx.MockTransport`` in a test). The bytes are replayed through
#: the same parser and budgets; this path never calls ``aread()`` or ``text``.
_BUFFERED_SLICE_BYTES = 64 * 1024


class _StreamProtocolError(Exception):
    """Internal typed failure raised by the bounded parser.

    The stream loop converts this into a ``ProviderFailure`` value. The message
    is fixed policy text and never contains response bytes or parser input.
    """

    def __init__(self, code: str, message: str, retryable: bool) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.retryable = retryable


class _SseDecoder:
    """Incremental SSE parser with byte, line, and event bounds.

    The parser accepts arbitrary raw chunk boundaries: CRLF may be split across
    two chunks, a UTF-8 sequence may be split anywhere, and a field prefix may
    arrive one byte at a time. Only complete lines are interpreted; data bytes
    are joined per event and decoded strictly once the event is complete, which
    is what makes split-byte input safe without per-chunk decoding.

    Previous end-of-stream semantics are preserved: a final line without a
    trailing newline is still processed, and an event that was never terminated
    by a blank line is still dispatched at EOF. A ``[DONE]`` event is left to
    the caller's existing completion logic.
    """

    def __init__(self) -> None:
        self._line = bytearray()
        self._data: list[bytes] = []
        self._data_bytes = 0
        self._skip_lf = False

    def feed(self, chunk: bytes) -> Iterator[bytes]:
        """Yield each complete event before inspecting the rest of the chunk."""
        for byte in chunk:
            if self._skip_lf:
                self._skip_lf = False
                if byte == 0x0A:  # LF completing a CRLF pair
                    continue
            if byte == 0x0D:  # CR terminates the line immediately
                self._skip_lf = True
                event = self._end_line()
            elif byte == 0x0A:  # LF
                event = self._end_line()
            else:
                if len(self._line) >= MAX_STREAM_LINE_BYTES:
                    raise _StreamProtocolError(
                        "provider_protocol_error",
                        "The model provider sent a streaming line larger than "
                        "the supported limit.",
                        True,
                    )
                self._line.append(byte)
                continue
            if event is not None:
                yield event

    def close(self) -> Iterator[bytes]:
        if self._line:
            event = self._end_line()
            if event is not None:
                yield event
        self._skip_lf = False
        event = self._dispatch()
        if event is not None:
            yield event

    def _end_line(self) -> bytes | None:
        line = bytes(self._line)
        self._line.clear()
        if not line:
            return self._dispatch()
        # Comments are ignored, but they still count against the raw response
        # and line budgets, so a keepalive flood cannot grow without limit.
        if line.startswith(b":"):
            return None
        if not line.startswith(b"data:"):
            return None
        value = line[5:]
        if value.startswith(b" "):
            value = value[1:]
        addition = len(value) + (1 if self._data else 0)
        if self._data_bytes + addition > MAX_STREAM_EVENT_BYTES:
            raise _StreamProtocolError(
                "provider_protocol_error",
                "The model provider sent a streaming event larger than the "
                "supported limit.",
                True,
            )
        self._data.append(value)
        self._data_bytes += addition
        return None

    def _dispatch(self) -> bytes | None:
        if not self._data:
            return None
        event = b"\n".join(self._data)
        self._data.clear()
        self._data_bytes = 0
        return event


async def _iter_raw_chunks(response: httpx.Response) -> AsyncIterator[bytes]:
    """Yield raw response-body chunks without content decoding.

    ``aiter_raw`` is the only network read: it does not decompress, split lines,
    or buffer the whole body. A response the transport already buffered before
    the caller could stream it (an injected test double, for example) is
    replayed in fixed slices. That compatibility path applies the same total
    budget and never adds an unbounded ``aread()``/``text`` read.
    """

    if response.is_stream_consumed:
        content = response.content
        for offset in range(0, len(content), _BUFFERED_SLICE_BYTES):
            yield content[offset : offset + _BUFFERED_SLICE_BYTES]
        return
    async for chunk in response.aiter_raw():
        if chunk:
            yield chunk


_WIRE_NAME = re.compile(r"[^A-Za-z0-9_-]")
_WIRE_NAME_MAX = 64
_WIRE_FALLBACK = "tool"
#: JSON Schema keywords a strict provider refuses at the top of a function's
#: ``parameters``. Nested uses are fine and are left alone.
_TOP_LEVEL_REFUSED = frozenset({"oneOf", "anyOf", "allOf", "not", "const", "enum"})


class _ToolNames:
    """Rewrite tool names onto the provider's function-name alphabet.

    OpenAI-compatible endpoints validate ``^[a-zA-Z0-9_-]{1,64}$``, while
    Kelp's skills are namespaced with dots (``web.search``). Substitution alone
    is ambiguous, so each request keeps its own forward/reverse pair and the
    model's tool calls are restored to the dotted name before they reach the
    loop. A name the model invents passes through untouched.
    """

    def __init__(self) -> None:
        self._forward: dict[str, str] = {}
        self._reverse: dict[str, str] = {}

    def wire(self, name: str) -> str:
        known = self._forward.get(name)
        if known is not None:
            return known
        base = _WIRE_NAME.sub("_", name).strip("_") or _WIRE_FALLBACK
        if len(base) > _WIRE_NAME_MAX:
            # Keep the name stable and unique when truncation is unavoidable.
            digest = hashlib.sha256(name.encode("utf-8", "surrogatepass")).hexdigest()
            base = f"{base[: _WIRE_NAME_MAX - 9]}_{digest[:8]}"
        wire = base
        suffix = 2
        while wire in self._reverse:
            tail = f"_{suffix}"
            wire = f"{base[: _WIRE_NAME_MAX - len(tail)]}{tail}"
            suffix += 1
        self._forward[name] = wire
        self._reverse[wire] = name
        return wire

    def original(self, wire: str) -> str:
        return self._reverse.get(wire, wire)


def _wire_parameters(parameters: Mapping[str, Any]) -> dict[str, Any]:
    """Drop top-level combinators a strict provider refuses.

    OpenAI validates function parameters as a plain object schema and rejects
    ``oneOf``/``anyOf``/``allOf``/``not``/``const``/``enum`` at the top level.
    Kelp's manifests use them to pin per-``kind`` requirements, and the loader
    validates every call against the untouched manifest, so the wire copy
    carries the object shape alone.
    """

    wired = {key: value for key, value in parameters.items() if key not in _TOP_LEVEL_REFUSED}
    wired.setdefault("type", "object")
    return wired


def _wire_tool(names: _ToolNames, tool: Mapping[str, Any]) -> dict[str, Any]:
    """One tool definition (or one tool call) with its function name rewritten."""

    wired = dict(tool)
    function = wired.get("function")
    if isinstance(function, Mapping):
        renamed = dict(function)
        name = renamed.get("name")
        if isinstance(name, str) and name:
            renamed["name"] = names.wire(name)
        parameters = renamed.get("parameters")
        if isinstance(parameters, Mapping):
            renamed["parameters"] = _wire_parameters(parameters)
        wired["function"] = renamed
    return wired


def _wire_message(names: _ToolNames, message: Mapping[str, Any]) -> dict[str, Any]:
    wired = dict(message)
    tool_calls = wired.get("tool_calls")
    if isinstance(tool_calls, list):
        wired["tool_calls"] = [
            _wire_tool(names, call) if isinstance(call, Mapping) else call
            for call in tool_calls
        ]
    name = wired.get("name")
    if wired.get("role") == "tool" and isinstance(name, str) and name:
        wired["name"] = names.wire(name)
    return wired


def completion_payload(
    request: ChatRequest, names: _ToolNames | None = None
) -> dict[str, Any]:
    """The exact JSON object this client posts for ``request``.

    The shape is part of the wire contract (model, messages, stream,
    ``include_usage``, temperature, optional ``max_tokens`` and tools). It is
    factored out so a caller that must bound the raw request bytes can measure
    what the client will actually send instead of duplicating this composition.
    Pass the same ``names`` registry the stream will use for event restoration;
    a fresh one is sufficient when the request has no tools.
    """

    names = names or _ToolNames()
    payload: dict[str, Any] = {
        "model": request.model,
        "messages": [_wire_message(names, message) for message in request.messages],
        "stream": True,
        "stream_options": {"include_usage": True},
        "temperature": request.temperature,
    }
    if request.max_tokens is not None:
        payload["max_tokens"] = max(1, int(request.max_tokens))
    if request.tools:
        payload["tools"] = [_wire_tool(names, tool) for tool in request.tools]
        payload["tool_choice"] = "auto"
    return payload


@dataclass
class _CallAccumulator:
    call_id: str = ""
    name: str = ""
    arguments: str = ""
    #: Decoded bytes already accumulated. Tracked incrementally so the limit is
    #: checked before ``arguments`` is extended, not after a large join.
    argument_bytes: int = 0


def _protocol_failure(message: str) -> ProviderFailure:
    """Fixed-text protocol failure: never includes response bytes."""

    return ProviderFailure("provider_protocol_error", message, retryable=True)


@dataclass
class _StreamState:
    calls: dict[int, _CallAccumulator] = field(default_factory=dict)
    finish_reason: str | None = None

    def handle(self, chunk: Mapping[str, Any]) -> list[ProviderEvent]:
        events: list[ProviderEvent] = []

        usage = chunk.get("usage")
        if isinstance(usage, Mapping):
            input_tokens = int(usage.get("prompt_tokens") or 0)
            output_tokens = int(usage.get("completion_tokens") or 0)
            total_tokens = int(usage.get("total_tokens") or input_tokens + output_tokens)
            if input_tokens or output_tokens:
                events.append(UsageReport(input_tokens, output_tokens, total_tokens))

        choices = chunk.get("choices")
        if not isinstance(choices, list):
            return events
        for choice in choices:
            if not isinstance(choice, Mapping):
                continue
            finish = choice.get("finish_reason")
            if isinstance(finish, str) and finish:
                self.finish_reason = finish
            delta = choice.get("delta")
            if not isinstance(delta, Mapping):
                continue
            content = delta.get("content")
            if isinstance(content, str) and content:
                events.append(TextDelta(content))
            tool_calls = delta.get("tool_calls")
            if not isinstance(tool_calls, list):
                continue
            for entry in tool_calls:
                if not isinstance(entry, Mapping):
                    continue
                raw_index = entry.get("index")
                if raw_index is None:
                    index = len(self.calls)
                elif isinstance(raw_index, int) and not isinstance(raw_index, bool):
                    index = raw_index
                else:
                    events.append(
                        _protocol_failure(
                            "The model provider sent a tool call without a "
                            "valid integer index."
                        )
                    )
                    return events
                if index < 0 or index >= MAX_TOOL_CALLS:
                    events.append(
                        _protocol_failure(
                            "The model provider sent a tool call index outside "
                            "the supported range."
                        )
                    )
                    return events
                if index not in self.calls and len(self.calls) >= MAX_TOOL_CALLS:
                    events.append(
                        _protocol_failure(
                            "The model provider sent more tool calls than the "
                            "supported limit."
                        )
                    )
                    return events
                accumulator = self.calls.setdefault(index, _CallAccumulator())
                if entry.get("id"):
                    accumulator.call_id = str(entry["id"])
                function = entry.get("function")
                if isinstance(function, Mapping):
                    name = function.get("name")
                    if isinstance(name, str) and name and not accumulator.name:
                        accumulator.name = name
                    arguments = function.get("arguments")
                    if isinstance(arguments, str):
                        try:
                            argument_bytes = len(arguments.encode("utf-8"))
                        except UnicodeEncodeError:
                            events.append(
                                ProviderFailure(
                                    "invalid_tool_arguments",
                                    "The model produced tool arguments that "
                                    "are not valid text.",
                                    retryable=False,
                                )
                            )
                            return events
                        if (
                            accumulator.argument_bytes + argument_bytes
                            > MAX_TOOL_ARGUMENT_BYTES
                        ):
                            events.append(
                                ProviderFailure(
                                    "invalid_tool_arguments",
                                    "The model produced tool arguments larger "
                                    "than the supported limit.",
                                    retryable=False,
                                )
                            )
                            return events
                        accumulator.arguments += arguments
                        accumulator.argument_bytes += argument_bytes
        return events

    def finish(self) -> list[ProviderEvent]:
        events: list[ProviderEvent] = []
        for index in sorted(self.calls):
            accumulator = self.calls[index]
            if not accumulator.name:
                continue
            raw = accumulator.arguments.strip()
            try:
                parsed = json.loads(raw) if raw else {}
            except (ValueError, RecursionError):
                return [
                    ProviderFailure(
                        "invalid_tool_arguments",
                        "The model produced tool arguments that are not valid JSON.",
                        retryable=False,
                    )
                ]
            if not isinstance(parsed, Mapping):
                return [
                    ProviderFailure(
                        "invalid_tool_arguments",
                        "The model produced tool arguments that are not a JSON object.",
                        retryable=False,
                    )
                ]
            events.append(
                ToolCallReady(
                    index=index,
                    call_id=accumulator.call_id or f"call_{index}",
                    name=accumulator.name,
                    arguments=dict(parsed),
                )
            )
        events.append(StreamEnd(self.finish_reason or "stop"))
        return events


class OpenAICompatibleClient:
    """Async streaming client for an OpenAI-compatible endpoint.

    Reuse one instance per process. The client is bound to one tenant and never
    sends ``ChatRequest.tenant_id`` upstream.
    """

    def __init__(
        self,
        config: KernelConfig,
        *,
        client: httpx.AsyncClient | None = None,
        ledger: EgressLedger | None = None,
        tenant_id: str = OWNER_TENANT_ID,
        trust_env: bool | None = None,
    ):
        if client is not None and trust_env is not None:
            # The injected client owns its transport policy. Accepting a second
            # flag would let ``client=..., trust_env=False`` look sealed while
            # the supplied client still trusts the environment. Refuse the
            # ambiguous call instead of silently ignoring one of the two.
            raise ValueError(
                "trust_env cannot be combined with an injected client: the "
                "injected client owns its own transport policy"
            )
        self._config = config
        self.tenant_id = tenant_id
        self._owns_client = client is None
        #: KEL-22 egress account. Public so ``build_app`` can attach the
        #: process ledger after construction, keeping ``ProviderClient(config)``
        #: a one-argument call for deployments and test harnesses that replace it.
        self.ledger = ledger
        #: The validated destination, or the fixed reason it is unusable. Both
        #: the completion URL and ``repr`` come from here; neither is built by
        #: concatenating the configured string.
        self._endpoint: ProviderEndpoint | None = None
        self._endpoint_error: ProviderEndpointError | None = None
        if config.base_url:
            try:
                self._endpoint = parse_provider_endpoint(config.base_url)
            except ProviderEndpointError as exc:
                self._endpoint_error = exc
        #: ``trust_env`` defaults to **false**: the internally owned transport
        #: must not inherit the process's ``HTTP(S)_PROXY`` or
        #: ``SSL_CERT_FILE``/``SSL_CERT_DIR``. A provider key and a transcript
        #: are tenant data, so an ambient proxy or CA bundle cannot be allowed
        #: to choose the peer that sees them. Deployments that deliberately
        #: front their endpoint with an environment-configured proxy or a
        #: private CA pass ``trust_env=True`` explicitly.
        #:
        #: An injected ``client`` is the caller's explicitly trusted seam: its
        #: transport configuration and lifecycle are used as given, and
        #: ``trust_env`` must be omitted. Passing both is refused so a flag
        #: cannot imply a sealing the injected client does not actually have.
        #: Redirects are still refused per request either way.
        self._client = client or httpx.AsyncClient(
            timeout=httpx.Timeout(
                connect=config.connect_timeout_s,
                read=config.read_timeout_s,
                write=config.request_write_timeout_s,
                pool=config.connect_timeout_s,
            ),
            follow_redirects=False,
            trust_env=False if trust_env is None else bool(trust_env),
        )

    @classmethod
    def from_env(cls, *, client: httpx.AsyncClient | None = None) -> "OpenAICompatibleClient":
        return cls(KernelConfig.from_env(), client=client)

    @property
    def config(self) -> KernelConfig:
        return self._config

    async def aclose(self) -> None:
        if self._owns_client:
            await self._client.aclose()

    async def __aenter__(self) -> "OpenAICompatibleClient":
        return self

    async def __aexit__(self, *exc_info: Any) -> None:
        await self.aclose()

    def __repr__(self) -> str:
        endpoint = self._endpoint
        origin = f"{endpoint.origin!r}" if endpoint is not None else "None"
        return (
            "ProviderClient("
            f"origin={origin}, "
            f"base_url_configured={self._config.base_url_configured}, "
            f"api_key_configured={self._config.api_key_configured})"
        )

    __str__ = __repr__

    def _record_egress(
        self, url: str, request_bytes: int, response_bytes: int, outcome: str
    ) -> None:
        """Ledger row for one completed, failed, or refused call.

        The recipient is resolved from the actual URL, so an operator-supplied
        ``KELP_PROVIDER_BASE_URL`` is recorded as ``unlisted`` rather than
        silently attributed to a host this repository documents.

        ``response_bytes`` is the raw body count: every byte the transport
        yielded to the bounded parser, including comments, blank separator
        lines, and SSE field prefixes. The earlier implementation counted only
        decoded ``data:`` payload bytes plus one per event, so its number was
        smaller than the wire cost and could not enforce a body budget.
        """

        if self.ledger is None:
            return
        try:
            host = urllib.parse.urlsplit(url).hostname
            self.ledger.record(
                recipient=recipient_for_host(host),
                purpose="chat.completions",
                request_bytes=request_bytes,
                response_bytes=response_bytes,
                outcome=outcome,
                method="POST",
                host=host,
            )
        except Exception:  # noqa: BLE001 - ledger is accounting, not traffic
            return

    async def stream(self, request: ChatRequest) -> AsyncIterator[ProviderEvent]:
        failure = tenant_failure(request, self.tenant_id)
        if failure is not None:
            yield failure
            return

        base_url = self._config.base_url
        if not base_url:
            yield ProviderFailure(
                "missing_base_url",
                "The model provider base URL is not configured (set KELP_PROVIDER_BASE_URL).",
                retryable=False,
            )
            return
        endpoint = self._endpoint
        if endpoint is None:
            # The value exists but fails the shared destination policy. The
            # message is the fixed policy text: it never repeats the
            # configured URL, which may carry a credential or a query token.
            # ``missing_base_url`` keeps the pre-request code the loop's
            # unbilled-failure accounting and the dashboard already know.
            message = (
                self._endpoint_error.message
                if self._endpoint_error is not None
                else "The model provider base URL is unusable."
            )
            yield ProviderFailure("missing_base_url", message, retryable=False)
            return
        if not self._config.api_key:
            yield ProviderFailure(
                "missing_api_key",
                "The model provider API key is not configured (set KELP_PROVIDER_API_KEY).",
                retryable=False,
            )
            return

        headers = {
            "Authorization": f"Bearer {self._config.api_key}",
            "Content-Type": "application/json",
            "Accept": "text/event-stream",
            # Refuse a compressed body instead of owning a decompression path
            # with no bounded output. HTTPX's default header would advertise
            # gzip/deflate/br, which this client does not decode while
            # streaming from ``aiter_raw``.
            "Accept-Encoding": "identity",
        }
        names = _ToolNames()
        payload = completion_payload(request, names)

        url = endpoint.completions_url
        # KEL-22: one ledger row per call. Counts only — the payload itself
        # (the transcript) never touches the ledger. This historical accounting
        # encoding is intentionally not the transport's encoder.
        request_bytes = len(
            json.dumps(
                payload, ensure_ascii=False, separators=(",", ":"), default=str
            ).encode("utf-8")
        )
        #: Raw body bytes consumed by the bounded parser. Counted per chunk
        #: before parsing, so a refused stream still reports what it read.
        response_bytes = 0
        outcome = "failed"
        try:
            async with self._client.stream(
                "POST",
                url,
                headers=headers,
                json=payload,
                # Even an injected client with ``follow_redirects=True`` must
                # not replay the bearer token to the ``Location`` origin.
                follow_redirects=False,
            ) as response:
                if 300 <= response.status_code < 400:
                    # A redirect is a different destination. Report it as the
                    # status failure it is; the credential never follows. The
                    # ledger keeps the existing ``provider_error`` outcome.
                    outcome = "provider_error"
                    yield _status_failure(response.status_code)
                    return
                if response.status_code >= 400:
                    outcome = "provider_error"
                    yield _status_failure(response.status_code)
                    return

                encoding = (
                    response.headers.get("content-encoding", "").strip().lower()
                )
                if encoding and encoding != "identity":
                    # ``aiter_raw`` would hand us compressed bytes. Refuse the
                    # body before any decoder, line split, or JSON allocation.
                    outcome = "provider_protocol_error"
                    yield ProviderFailure(
                        "provider_protocol_error",
                        "The model provider sent a compressed streaming response "
                        "that identity encoding did not request.",
                        retryable=True,
                    )
                    return

                state = _StreamState()
                decoder = _SseDecoder()
                saw_done = False

                def consume(payload: bytes) -> tuple[bool, list[ProviderEvent]]:
                    try:
                        data = payload.decode("utf-8", "strict")
                    except UnicodeDecodeError:
                        raise _StreamProtocolError(
                            "provider_protocol_error",
                            "The model provider sent streaming data that is not "
                            "valid UTF-8.",
                            True,
                        ) from None
                    if not data.strip():
                        return False, []
                    if data.strip() == "[DONE]":
                        return True, []
                    try:
                        chunk = json.loads(data)
                    except (ValueError, RecursionError):
                        raise _StreamProtocolError(
                            "provider_protocol_error",
                            "The model provider sent a malformed streaming chunk.",
                            True,
                        ) from None
                    if not isinstance(chunk, Mapping):
                        raise _StreamProtocolError(
                            "provider_protocol_error",
                            "The model provider sent a non-object streaming chunk.",
                            True,
                        )
                    try:
                        events = state.handle(chunk)
                    except (TypeError, ValueError, OverflowError):
                        # A JSON-valid chunk with an unusable field type (for
                        # example non-numeric usage counters) is still a
                        # protocol failure, never an exception into the loop.
                        raise _StreamProtocolError(
                            "provider_protocol_error",
                            "The model provider sent a malformed streaming chunk.",
                            True,
                        ) from None
                    return False, events

                async def payloads() -> AsyncGenerator[bytes, None]:
                    nonlocal response_bytes
                    async for raw in _iter_raw_chunks(response):
                        if not raw:
                            continue
                        if response_bytes + len(raw) > MAX_STREAM_RESPONSE_BYTES:
                            # The transport already produced these bytes, so
                            # the ledger counts them before the refusal; the
                            # parser never allocates an event from them.
                            response_bytes += len(raw)
                            raise _StreamProtocolError(
                                "provider_protocol_error",
                                "The model provider sent a streaming response "
                                "larger than the supported limit.",
                                True,
                            )
                        response_bytes += len(raw)
                        for payload in decoder.feed(raw):
                            yield payload
                    for payload in decoder.close():
                        yield payload

                try:
                    async with aclosing(payloads()) as incoming:
                        async for frame in incoming:
                            saw_done, events = consume(frame)
                            for event in events:
                                if isinstance(event, ProviderFailure):
                                    outcome = event.code
                                    yield event
                                    return
                                yield event
                            if saw_done:
                                break
                except _StreamProtocolError as exc:
                    outcome = exc.code
                    yield ProviderFailure(exc.code, exc.message, exc.retryable)
                    return

                if not saw_done and state.finish_reason is None:
                    # Neither a [DONE] marker nor any finish_reason: the
                    # connection was cut mid-answer. Treating it as a clean
                    # "stop" would present a truncated answer as complete.
                    # (A stream with a finish_reason but no [DONE] stays
                    # accepted for servers that omit the marker.)
                    outcome = "provider_protocol_error"
                    yield ProviderFailure(
                        "provider_protocol_error",
                        "The model provider ended the stream before completing the response.",
                        retryable=True,
                    )
                    return

                for event in state.finish():
                    if isinstance(event, ProviderFailure):
                        outcome = event.code
                        yield event
                        return
                    # The endpoint sees (and echoes) wire names; the loop and
                    # every stored transcript keep the dotted skill name.
                    if isinstance(event, ToolCallReady):
                        event = replace(event, name=names.original(event.name))
                    yield event
                outcome = "completed"
        except httpx.TimeoutException:
            outcome = "timeout"
            yield ProviderFailure(
                "provider_timeout",
                "The model provider did not respond within the configured timeout.",
                retryable=True,
            )
        except httpx.HTTPError as exc:
            outcome = "unreachable"
            yield ProviderFailure(
                "provider_unreachable",
                f"Could not reach the model provider ({type(exc).__name__}).",
                retryable=True,
            )
        finally:
            self._record_egress(url, request_bytes, response_bytes, outcome)
