"""Qualification-only prompt byte limits at the ChatService boundary.

The option is deliberately not wired to the server, launcher, or any model
alias: these tests prove only the service contract using the real
``ChatService``/``ChatStore`` path, the repository's synthetic provider, and
the real OpenAI-compatible provider over an isolated ``httpx.MockTransport``
where the exact serialized body matters.
"""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from typing import Any, Mapping, Sequence

import httpx
import pytest

import chat.service as service_module
from chat import ChatService, ChatStore
from chat.store import new_id
from kernel import ChatRequest, KernelConfig, OpenAICompatibleClient, TurnBudget
from kernel.providers.openai_compatible import completion_payload

from .chatkit import MODEL, StubProvider, send_and_wait, text_script

LOCAL_MODEL = "kelp-preview-local"
RAW_BODY_BYTES = 64 * 1024


class _SnapshotProvider(StubProvider):
    """Record the exact provider request messages, before the reply is added."""

    def __init__(self, scripts: Sequence[Sequence[Any]]):
        super().__init__(scripts)
        self.sent: list[list[dict[str, Any]]] = []

    async def stream(self, request: Any) -> Any:
        self.sent.append([dict(message) for message in request.messages])
        async for event in super().stream(request):
            yield event


def _service(
    tmp_path: Path,
    scripts: Sequence[Sequence[Any]],
    *,
    model: str | None = None,
    **kwargs: Any,
) -> tuple[ChatService, ChatStore, _SnapshotProvider]:
    store = ChatStore(tmp_path / "chat.db")
    provider = _SnapshotProvider(scripts)
    selected_model = (
        model
        if model is not None
        else (
            LOCAL_MODEL
            if kwargs.get("qualification_history_limits")
            else MODEL
        )
    )
    service = ChatService(
        store=store, provider=provider, model=selected_model, **kwargs
    )
    return service, store, provider


def _seed_pair(
    store: ChatStore,
    thread_id: str,
    *,
    user_text: str,
    assistant_text: str,
) -> None:
    turn_id = new_id("turn")
    user = store.create_message(
        thread_id=thread_id,
        turn_id=turn_id,
        role="user",
        status="complete",
        blocks=[{"type": "text", "text": user_text}],
    )
    assistant = store.create_message(
        thread_id=thread_id,
        turn_id=turn_id,
        role="assistant",
        status="complete",
        blocks=[{"type": "text", "text": assistant_text}],
    )
    store.create_turn(
        thread_id=thread_id,
        user_message_id=user["id"],
        assistant_message_id=assistant["id"],
        client_turn_id=None,
        budget={},
        turn_id=turn_id,
    )
    store.update_turn(turn_id, state="finished", reason="stop")


def _errors(store: ChatStore, thread_id: str) -> list[dict[str, Any]]:
    return [
        event
        for event in store.events_after(thread_id)
        if event["type"] == "error"
    ]


def _assert_refused(
    store: ChatStore,
    provider: _SnapshotProvider,
    thread_id: str,
    *,
    prompt: str,
) -> None:
    assert provider.requests == []
    assert provider.sent == []
    finished = store.get_turn(store.latest_turn(thread_id)["id"])
    assert finished["state"] == "finished"
    assert finished["reason"] == "error"
    errors = _errors(store, thread_id)
    assert errors
    error = errors[-1]
    assert error["code"] == "invalid_message"
    assert error["retryable"] is False
    assert error["details"] is None
    # Diagnostics stay fixed copy and never carry the refused text.
    assert prompt not in json.dumps(error)


def _assert_stored_refusal(store: ChatStore, thread_id: str, *, prompt: str) -> None:
    """Assert the turn settled as the fixed non-retryable refusal."""

    finished = store.get_turn(store.latest_turn(thread_id)["id"])
    assert finished["state"] == "finished"
    assert finished["reason"] == "error"
    errors = _errors(store, thread_id)
    assert errors
    error = errors[-1]
    assert error["code"] == "invalid_message"
    assert error["retryable"] is False
    assert error["details"] is None
    assert prompt not in json.dumps(error)
    assert store.get_message(finished["assistant_message_id"])["status"] == "error"


def _text_stream(text: str) -> str:
    chunks = [
        {"choices": [{"delta": {"content": text}}]},
        {"choices": [{"delta": {}, "finish_reason": "stop"}]},
    ]
    return "\n\n".join(f"data: {json.dumps(chunk)}" for chunk in chunks) + (
        "\n\ndata: [DONE]\n\n"
    )


def _http_body(
    messages: Sequence[Mapping[str, Any]],
    *,
    model: str = LOCAL_MODEL,
    max_tokens: int = 1024,
    temperature: float = 0.2,
) -> bytes:
    """The body HTTPX itself produces for the fixed first-step request."""

    request = ChatRequest(
        model=model,
        messages=messages,
        max_tokens=max_tokens,
        temperature=temperature,
    )
    return httpx.Request(
        "POST",
        "http://127.0.0.1/",
        json=completion_payload(request),
    ).content


def _real_service(
    tmp_path: Path,
    *,
    model: str = LOCAL_MODEL,
    **kwargs: Any,
) -> tuple[ChatService, ChatStore, list[httpx.Request], httpx.AsyncClient]:
    """Compose ChatService over the real provider with a capturing transport."""

    store = ChatStore(tmp_path / "chat.db")
    captured: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        captured.append(request)
        return httpx.Response(
            200,
            headers={"content-type": "text/event-stream"},
            text=_text_stream("ok"),
        )

    http = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    config = KernelConfig(
        api_key="test-key-not-a-real-secret",
        base_url="http://127.0.0.1:9/v1",
    )
    provider = OpenAICompatibleClient(config, client=http)
    service = ChatService(
        store=store,
        provider=provider,
        model=model,
        config=config,
        **kwargs,
    )
    return service, store, captured, http


def test_exact_per_message_and_total_utf8_boundaries_are_accepted(
    tmp_path: Path,
) -> None:
    service, store, provider = _service(
        tmp_path,
        [text_script("ok")],
        qualification_history_limits=True,
    )
    try:
        thread = service.create_thread()
        # 3-byte code points: exactly 4096 and 2048 UTF-8 bytes, while the
        # character counts are larger. This proves the boundary is bytes.
        pair_one_user = "世" * 1365 + "a"
        pair_one_assistant = "界" * 1365 + "b"
        pair_two_user = "世" * 682 + "cc"
        pair_two_assistant = "界" * 682 + "dd"
        assert len(pair_one_user.encode("utf-8")) == 4096
        assert len(pair_one_assistant.encode("utf-8")) == 4096
        assert len(pair_two_user.encode("utf-8")) == 2048
        assert len(pair_two_assistant.encode("utf-8")) == 2048
        _seed_pair(
            store,
            thread["id"],
            user_text=pair_one_user,
            assistant_text=pair_one_assistant,
        )
        _seed_pair(
            store,
            thread["id"],
            user_text=pair_two_user,
            assistant_text=pair_two_assistant,
        )
        prompt = "e" * 4096

        async def scenario() -> None:
            await send_and_wait(
                service, thread["id"], prompt, client_turn_id="ct-qb-exact"
            )

            # 4096 + 4096 + 2048 + 2048 + 4096 == 16384 UTF-8 bytes.
            assert provider.sent == [
                [
                    {"role": "user", "content": pair_one_user},
                    {"role": "assistant", "content": pair_one_assistant},
                    {"role": "user", "content": pair_two_user},
                    {"role": "assistant", "content": pair_two_assistant},
                    {"role": "user", "content": prompt},
                ]
            ]
            assert len(provider.requests) == 1
            assert (
                sum(
                    len(message["content"].encode("utf-8"))
                    for message in provider.sent[0]
                )
                == 16384
            )

        asyncio.run(scenario())
    finally:
        store.close()


def test_real_provider_serialization_preserves_escaped_text_at_the_boundary(
    tmp_path: Path,
) -> None:
    service, store, captured, http = _real_service(
        tmp_path, qualification_history_limits=True
    )
    try:
        thread = service.create_thread()
        # Exactly 16384 UTF-8 content bytes across 5 messages, with quotes,
        # backslashes, newline and tab that the provider must escape on the
        # wire yet preserve byte-for-byte when decoded.
        pair_one_user = "世" * 1364 + '"' + "\\" + "\n" + "a"
        pair_one_assistant = "界" * 1364 + '"' + "\\" + "\t" + "b"
        pair_two_user = "世" * 682 + "cc"
        pair_two_assistant = "界" * 682 + "dd"
        prompt = "e" * 4096
        expected = [
            pair_one_user,
            pair_one_assistant,
            pair_two_user,
            pair_two_assistant,
            prompt,
        ]
        assert [len(text.encode("utf-8")) for text in expected] == [
            4096,
            4096,
            2048,
            2048,
            4096,
        ]
        _seed_pair(
            store,
            thread["id"],
            user_text=pair_one_user,
            assistant_text=pair_one_assistant,
        )
        _seed_pair(
            store,
            thread["id"],
            user_text=pair_two_user,
            assistant_text=pair_two_assistant,
        )

        asyncio.run(
            send_and_wait(
                service, thread["id"], prompt, client_turn_id="ct-qb-real-boundary"
            )
        )

        assert len(captured) == 1
        raw = captured[0].content
        body = json.loads(raw)
        assert body["model"] == LOCAL_MODEL
        assert [message["role"] for message in body["messages"]] == [
            "user",
            "assistant",
            "user",
            "assistant",
            "user",
        ]
        assert [message["content"] for message in body["messages"]] == expected
        assert len(raw) <= RAW_BODY_BYTES
        assert (
            sum(
                len(message["content"].encode("utf-8"))
                for message in body["messages"]
            )
            == 16384
        )
        assert raw == _http_body(
            [
                {
                    "role": "user" if index % 2 == 0 else "assistant",
                    "content": content,
                }
                for index, content in enumerate(expected)
            ]
        )
        # The first loop step uses ChatRequest's actual default; the sealed
        # runtime does not wire KernelConfig into it.
        assert body["temperature"] == 0.2
    finally:
        store.close()
        asyncio.run(http.aclose())


def test_current_prompt_over_the_per_message_byte_limit_is_refused(
    tmp_path: Path,
) -> None:
    service, store, provider = _service(
        tmp_path,
        [text_script("never")],
        qualification_history_limits=True,
    )
    try:
        thread = service.create_thread()
        # 1366 characters, 4098 UTF-8 bytes: over the byte limit only.
        prompt = "世" * 1366

        async def scenario() -> None:
            await send_and_wait(
                service, thread["id"], prompt, client_turn_id="ct-qb-oversize"
            )

            _assert_refused(store, provider, thread["id"], prompt=prompt)

        asyncio.run(scenario())
    finally:
        store.close()


def test_oversized_history_message_refuses_instead_of_dropping_pairs(
    tmp_path: Path,
) -> None:
    service, store, provider = _service(
        tmp_path,
        [text_script("never")],
        qualification_history_limits=True,
    )
    try:
        thread = service.create_thread()
        _seed_pair(
            store,
            thread["id"],
            user_text="older question",
            assistant_text="older answer",
        )
        _seed_pair(
            store,
            thread["id"],
            user_text="newer question",
            assistant_text="y" * 4097,
        )

        async def scenario() -> None:
            await send_and_wait(
                service, thread["id"], "now", client_turn_id="ct-qb-history"
            )

            # The newest pair is over the per-message limit while every other
            # message fits. The turn must refuse rather than silently send the
            # older pair alone or truncate the assistant text.
            _assert_refused(store, provider, thread["id"], prompt="now")

        asyncio.run(scenario())
    finally:
        store.close()


def test_aggregate_overrun_with_each_message_within_budget_is_refused(
    tmp_path: Path,
) -> None:
    service, store, provider = _service(
        tmp_path,
        [text_script("never")],
        qualification_history_limits=True,
    )
    try:
        thread = service.create_thread()
        for index in range(4):
            _seed_pair(
                store,
                thread["id"],
                user_text=f"{index}" * 2048,
                assistant_text=f"{index + 4}" * 2048,
            )
        prompt = "now"

        async def scenario() -> None:
            await send_and_wait(
                service, thread["id"], prompt, client_turn_id="ct-qb-aggregate"
            )

            # 4 pairs x 4096 bytes + 3 bytes == 16387: every message is at or
            # below 4096 bytes, but the request total is over 16384.
            _assert_refused(store, provider, thread["id"], prompt=prompt)

        asyncio.run(scenario())
    finally:
        store.close()


@pytest.mark.parametrize("explicit_false", [False, True])
def test_ordinary_mode_keeps_the_existing_prompt_bounds(
    tmp_path: Path, explicit_false: bool
) -> None:
    kwargs: dict[str, Any] = (
        {"qualification_history_limits": False} if explicit_false else {}
    )
    service, store, provider = _service(
        tmp_path, [text_script("ok")], **kwargs
    )
    try:
        thread = service.create_thread()
        history: list[tuple[str, str]] = []
        for index in range(2):
            user_text = f"{index}" * 5000
            assistant_text = f"{index + 4}" * 5000
            history.append((user_text, assistant_text))
            _seed_pair(
                store,
                thread["id"],
                user_text=user_text,
                assistant_text=assistant_text,
            )
        prompt = "z" * 4096

        async def scenario() -> None:
            await send_and_wait(
                service, thread["id"], prompt, client_turn_id="ct-qb-ordinary"
            )

            # Both the per-message 4096-byte rule and the 16384-byte total
            # would be violated, but ordinary mode has no such budget.
            assert len(provider.sent) == 1
            sent = provider.sent[0]
            expected_history = [
                message
                for user_text, assistant_text in history
                for message in (
                    {"role": "user", "content": user_text},
                    {"role": "assistant", "content": assistant_text},
                )
            ]
            assert sent == [*expected_history, {"role": "user", "content": prompt}]
            assert (
                sum(
                    len(message["content"].encode("utf-8"))
                    for message in sent
                )
                == 2 * 2 * 5000 + 4096
            )
            assert len(provider.requests) == 1

        asyncio.run(scenario())
    finally:
        store.close()


def test_unencodable_current_prompt_is_refused_as_invalid_message(
    tmp_path: Path,
) -> None:
    service, store, provider = _service(
        tmp_path,
        [text_script("never")],
        qualification_history_limits=True,
    )
    try:
        thread = service.create_thread()
        turn_id = new_id("turn")
        user = store.create_message(
            thread_id=thread["id"],
            turn_id=turn_id,
            role="user",
            status="pending",
            blocks=[{"type": "text", "text": "stored placeholder"}],
        )
        assistant = store.create_message(
            thread_id=thread["id"],
            turn_id=turn_id,
            role="assistant",
            status="streaming",
            blocks=[],
        )
        store.create_turn(
            thread_id=thread["id"],
            user_message_id=user["id"],
            assistant_message_id=assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id=turn_id,
        )

        # A lone surrogate is a valid Python string but cannot be encoded as
        # strict UTF-8. It passes the existing 1..8000 character boundary.
        asyncio.run(service._run_turn(turn_id, "\ud800"))

        assert provider.requests == []
        assert provider.sent == []
        finished = store.get_turn(turn_id)
        assert finished["state"] == "finished"
        assert finished["reason"] == "error"
        errors = _errors(store, thread["id"])
        assert errors
        assert errors[-1]["code"] == "invalid_message"
        assert errors[-1]["retryable"] is False
        assert errors[-1]["details"] is None
        assert store.get_message(assistant["id"])["status"] == "error"
    finally:
        store.close()


def test_nul_content_is_refused_before_the_real_provider_is_called(
    tmp_path: Path,
) -> None:
    service, store, captured, http = _real_service(
        tmp_path, qualification_history_limits=True
    )
    try:
        thread = service.create_thread()
        prompt = "before\x00after"

        asyncio.run(
            send_and_wait(service, thread["id"], prompt, client_turn_id="ct-qb-nul")
        )

        # The Rust projector refuses NUL in any content before the bridge is
        # reached; the service must settle the turn without a provider call.
        assert captured == []
        _assert_stored_refusal(store, thread["id"], prompt=prompt)
    finally:
        store.close()
        asyncio.run(http.aclose())


def test_transcript_shape_requires_exact_keys_roles_and_count(
    tmp_path: Path,
) -> None:
    service, store, _provider = _service(
        tmp_path,
        [text_script("never")],
        qualification_history_limits=True,
    )
    try:
        # The fixed composer's store read is capped at eight pairs (17
        # messages), so 31 is a defense-in-depth service invariant rather than
        # a reachable history selection. The sealed projector accepts at most
        # 31 messages; 31 is admitted, 32/33 and bad shapes are refused.
        messages = [
            {
                "role": "user" if index % 2 == 0 else "assistant",
                "content": "x",
            }
            for index in range(33)
        ]

        assert service._qualification_transcript_fits(messages[:31]) is True
        assert service._qualification_transcript_fits(messages[:32]) is False
        assert service._qualification_transcript_fits(messages) is False
        assert service._qualification_request_fits(messages) is False

        wrong_role = [dict(message) for message in messages[:31]]
        wrong_role[0]["role"] = "assistant"
        assert service._qualification_transcript_fits(wrong_role) is False

        extra_key = [dict(message) for message in messages[:31]]
        extra_key[0]["name"] = "user"
        assert service._qualification_transcript_fits(extra_key) is False

        missing_content = [dict(message) for message in messages[:31]]
        missing_content[0].pop("content")
        assert service._qualification_transcript_fits(missing_content) is False
    finally:
        store.close()


def test_json_escape_expansion_over_the_raw_body_cap_is_refused(
    tmp_path: Path,
) -> None:
    service, store, captured, http = _real_service(
        tmp_path, qualification_history_limits=True
    )
    try:
        thread = service.create_thread()
        # One pair of 4095 control bytes plus a 3000-control-byte prompt is
        # 11190 content bytes, so every content and the total fit the UTF-8
        # content budgets. Every 0x01 escapes to six bytes in the raw provider
        # JSON, so the actual body is over 64 KiB.
        control = "\u0001" * 4095
        _seed_pair(
            store,
            thread["id"],
            user_text=control,
            assistant_text=control,
        )
        prompt = "\u0001" * 3000
        # Prove the constructed transcript is inside the content budgets but
        # its actual provider JSON is over the raw cap; otherwise this test
        # would not distinguish the new check from the earlier content limits.
        expected = [
            {"role": "user", "content": control},
            {"role": "assistant", "content": control},
            {"role": "user", "content": prompt},
        ]
        assert sum(
            len(message["content"].encode("utf-8")) for message in expected
        ) == 11190
        assert (
            len(_http_body(expected))
            > RAW_BODY_BYTES
        )

        asyncio.run(
            send_and_wait(
                service, thread["id"], prompt, client_turn_id="ct-qb-escaped"
            )
        )

        assert captured == []
        _assert_stored_refusal(store, thread["id"], prompt=prompt)
    finally:
        store.close()
        asyncio.run(http.aclose())


def test_qualification_refuses_tools_before_the_real_provider_is_called(
    tmp_path: Path,
) -> None:
    service, store, captured, http = _real_service(
        tmp_path,
        qualification_history_limits=True,
        tools=[
            {
                "type": "function",
                "function": {"name": "web_search", "parameters": {}},
            }
        ],
    )
    try:
        thread = service.create_thread()
        prompt = "hello"

        asyncio.run(
            send_and_wait(
                service, thread["id"], prompt, client_turn_id="ct-qb-tools"
            )
        )

        # The sealed projector admits no tools member at all.
        assert captured == []
        _assert_stored_refusal(store, thread["id"], prompt=prompt)
    finally:
        store.close()
        asyncio.run(http.aclose())


def test_qualification_refuses_a_wrong_model_alias_before_provider(
    tmp_path: Path,
) -> None:
    service, store, captured, http = _real_service(
        tmp_path,
        model=MODEL,
        qualification_history_limits=True,
    )
    try:
        thread = service.create_thread()
        prompt = "hello"

        asyncio.run(
            send_and_wait(
                service, thread["id"], prompt, client_turn_id="ct-qb-model"
            )
        )

        assert captured == []
        _assert_stored_refusal(store, thread["id"], prompt=prompt)
    finally:
        store.close()
        asyncio.run(http.aclose())


def test_qualification_accepts_max_first_step_tokens_and_refuses_oversized_budget(
    tmp_path: Path,
) -> None:
    service, store, captured, http = _real_service(
        tmp_path,
        qualification_history_limits=True,
        budget=TurnBudget(max_tokens_per_step=4096, max_output_tokens=4096),
    )
    try:
        thread = service.create_thread()
        asyncio.run(
            send_and_wait(
                service, thread["id"], "hello", client_turn_id="ct-qb-token-max"
            )
        )
        assert len(captured) == 1
        assert json.loads(captured[0].content)["max_tokens"] == 4096
    finally:
        store.close()
        asyncio.run(http.aclose())

    oversized_root = tmp_path / "oversized"
    oversized_root.mkdir()
    oversized, oversized_store, oversized_captured, oversized_http = (
        _real_service(
            oversized_root,
            qualification_history_limits=True,
            budget=TurnBudget(max_tokens_per_step=4097, max_output_tokens=8192),
        )
    )
    try:
        thread = oversized.create_thread()
        asyncio.run(
            send_and_wait(
                oversized,
                thread["id"],
                "hello",
                client_turn_id="ct-qb-token-over",
            )
        )
        assert oversized_captured == []
        _assert_stored_refusal(oversized_store, thread["id"], prompt="hello")
    finally:
        oversized_store.close()
        asyncio.run(oversized_http.aclose())


@pytest.mark.parametrize(
    "drifted_temperature",
    [float("nan"), float("inf"), 2.1, -0.1],
)
def test_qualification_validates_the_first_step_temperature_default(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    drifted_temperature: float,
) -> None:
    service, store, _provider = _service(
        tmp_path,
        [text_script("never")],
        qualification_history_limits=True,
    )
    try:
        messages = [{"role": "user", "content": "x"}]
        default = ChatRequest(model=LOCAL_MODEL, messages=messages)
        assert default.temperature == 0.2
        assert service._qualification_request_fits(messages) is True

        real_request = service_module.ChatRequest

        def drifted_request(*args: Any, **kwargs: Any) -> ChatRequest:
            kwargs["temperature"] = drifted_temperature
            return real_request(*args, **kwargs)

        monkeypatch.setattr(service_module, "ChatRequest", drifted_request)
        assert service._qualification_request_fits(messages) is False
    finally:
        store.close()


def test_qualification_measurement_uses_httpx_json_encoder_and_fails_closed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    service, store, _provider = _service(
        tmp_path,
        [text_script("never")],
        qualification_history_limits=True,
    )
    try:
        messages = [{"role": "user", "content": "x"}]
        # HTTPX's public json= encoder rejects non-finite floats. The historical
        # ledger json.dumps path would have emitted NaN and accepted this body.
        monkeypatch.setattr(
            service_module,
            "completion_payload",
            lambda _request: {"model": LOCAL_MODEL, "value": float("nan")},
        )
        assert service._qualification_request_fits(messages) is False
    finally:
        store.close()


@pytest.mark.parametrize(
    ("extra_plain", "expected_body", "accepted"),
    [(0, 65535, True), (1, 65536, True), (2, 65537, False)],
)
def test_raw_http_body_boundary_uses_actual_httpx_json_encoding(
    tmp_path: Path,
    extra_plain: int,
    expected_body: int,
    accepted: bool,
) -> None:
    service, store, captured, http = _real_service(
        tmp_path, qualification_history_limits=True
    )
    try:
        thread = service.create_thread()
        control = "\u0001" * 4000
        _seed_pair(
            store,
            thread["id"],
            user_text=control,
            assistant_text=control,
        )
        prompt = "\u0001" * 2885 + "a" * extra_plain
        expected = [
            {"role": "user", "content": control},
            {"role": "assistant", "content": control},
            {"role": "user", "content": prompt},
        ]
        # The ±1 cases are ordinary transcript content, not padding after the
        # JSON document: 4000/4000/2885 control bytes plus 0..2 plain bytes.
        assert len(_http_body(expected)) == expected_body
        assert sum(
            len(message["content"].encode("utf-8")) for message in expected
        ) <= 16384

        asyncio.run(
            send_and_wait(
                service,
                thread["id"],
                prompt,
                client_turn_id=f"ct-qb-raw-{expected_body}",
            )
        )

        if accepted:
            assert len(captured) == 1
            assert len(captured[0].content) == expected_body
            decoded = json.loads(captured[0].content)
            assert decoded["messages"][-1]["content"] == prompt
        else:
            assert captured == []
            _assert_stored_refusal(store, thread["id"], prompt=prompt)
    finally:
        store.close()
        asyncio.run(http.aclose())
