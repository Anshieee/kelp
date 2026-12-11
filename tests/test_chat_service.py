"""Turn orchestration: cards, budgets, approvals, stop/retry, recovery."""

from __future__ import annotations

import asyncio
import json
import sqlite3
import threading
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Awaitable, Callable, Iterator, Sequence

import pytest

import chat.service as chat_service
from chat import ArtifactError, ArtifactRegistry, ChatService, ChatStore, cards
from chat.errors import ChatError as ChatErrorType
from chat.store import new_id
from chat.stream import sse_frames
from chat.tenancy import TenantContext
from chat.tool_projection import ToolProjection
from kernel import CallableToolExecutor, RegistryToolExecutor, ToolCall, TurnBudget
from kernel.events import TokenDelta, ToolCallFinished, ToolCallStarted
from kernel.provider import ProviderFailure, StreamEnd, TextDelta, ToolCallReady, UsageReport
from kernel.text_filter import REDACTION_MARKER
from skills.builtin.docs_answer.handler import ARTIFACT_UNAVAILABLE_MESSAGE
from skills.context import ApprovalRequest
from skills.loader import SkillRegistry

from .chatkit import (
    MODEL,
    StubProvider,
    executor_factory,
    make_service,
    send_and_wait,
    text_script,
    tool_script,
    wait_until,
)

BUILTIN_ROOT = Path(__file__).resolve().parents[1] / "skills" / "builtin"


def event_types(store: object, thread_id: str) -> list[str]:
    return [event["type"] for event in store.events_after(thread_id)]  # type: ignore[attr-defined]


def test_text_turn_streams_in_order_and_carries_kernel_limits(tmp_path: Path) -> None:
    service, store, _provider = make_service(
        tmp_path, [text_script("Hello there")], budget=TurnBudget(max_steps=3)
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "hi")
            events = store.events_after(thread["id"])
            assert [event["type"] for event in events] == [
                "message_created",
                "message_created",
                "thread_updated",
                "turn_started",
                "token_delta",
                "usage_updated",
                "turn_finished",
            ]
            started = next(event for event in events if event["type"] == "turn_started")
            assert started["limits"]["max_steps"] == 3
            finished = events[-1]
            assert finished["reason"] == "stop"
            assert finished["message_status"] == "complete"
            assistant = store.get_message(payload["assistant_message_id"])
            assert assistant["status"] == "complete"
            assert assistant["blocks"] == [{"type": "text", "text": "Hello there"}]
            user = store.get_message(payload["user_message_id"])
            assert user["status"] == "complete"

        asyncio.run(scenario())
    finally:
        store.close()


def make_live_text_state(service: ChatService) -> chat_service._TurnState:
    thread_id = service.create_thread()["id"]
    turn_id = "turn_live"
    user, assistant = [
        service.store.create_message(
            thread_id=thread_id, turn_id=turn_id, role=role, status="streaming",
            blocks=[],
        )
        for role in ("user", "assistant")
    ]
    state = chat_service._TurnState(
        turn={"id": turn_id}, thread_id=thread_id, user_id=user["id"],
        assistant_id=assistant["id"], model=MODEL,
    )
    service._live_blocks[state.assistant_id] = state.blocks
    return state


def replay_frames(service: ChatService, thread_id: str, after: int) -> list[dict]:
    return [
        json.loads(frame.split("data: ", 1)[1])
        for frame in sse_frames(service.store, service.bus, thread_id, after=after, idle=0)
    ]


def test_token_delta_snapshot_and_sse_resume_share_commit(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    service, store, _provider = make_service(tmp_path, [])
    with store, ChatStore(store.path) as reader:
        reader_service = ChatService(store=reader, model=MODEL)
        state = make_live_text_state(service)
        thread_id, message_id = state.thread_id, state.assistant_id
        service._handle_kernel_event(state, TokenDelta(text="same", step=1))
        alias = service._live_blocks[message_id]
        old_tail = alias[-1]
        _, generation = service.bus.watch(thread_id)
        old_view = []
        notifications = []
        append_event = store.append_event
        publish = service.bus.publish

        def append_then_read(*args: Any, **kwargs: Any) -> dict:
            event = append_event(*args, **kwargs)
            # At this point INSERT has happened, but not the block write.
            old_view.append(reader_service.get_thread(thread_id))
            assert old_view[-1]["last_seq"] == 1
            assert alias == [{"type": "text", "text": "same"}]
            assert service.bus.watch(thread_id)[1] == generation
            return event

        def publish_after_read(notified_id: str) -> None:
            assert notified_id == thread_id
            assert reader.get_blocks(message_id) == [{"type": "text", "text": "samesame"}]
            assert reader.last_seq(thread_id) == 2
            assert state.blocks is alias
            assert alias == [{"type": "text", "text": "samesame"}]
            assert (state.steps, state.text_open) == (2, True)
            notifications.append(notified_id)
            publish(notified_id)

        assert reader._conn.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
        with monkeypatch.context() as patch:
            patch.setattr(store, "append_event", append_then_read)
            patch.setattr(service.bus, "publish", publish_after_read)
            service._handle_kernel_event(state, TokenDelta(text="same", step=2))

        (old,) = old_view
        new = reader_service.get_thread(thread_id)

        def assistant_blocks(snapshot: dict) -> list[dict]:
            return next(msg["blocks"] for msg in snapshot["messages"] if msg["id"] == message_id)

        assert old_tail == {"type": "text", "text": "same"}
        assert notifications == [thread_id]
        assert assistant_blocks(old) == [{"type": "text", "text": "same"}]
        assert assistant_blocks(new) == [{"type": "text", "text": "samesame"}]
        assert (old["last_seq"], new["last_seq"]) == (1, 2)
        (first, second) = replay_frames(reader_service, thread_id, 0)
        for seq, event in enumerate((first, second), 1):
            assert event == {
                "type": "token_delta", "seq": seq, "thread_id": thread_id,
                "turn_id": state.turn["id"], "message_id": message_id,
                "text": "same", "step": seq, "ts": event["ts"],
            }
        assert replay_frames(reader_service, thread_id, old["last_seq"]) == [second]
        assert replay_frames(reader_service, thread_id, new["last_seq"]) == []

        service._handle_kernel_event(state, TokenDelta(text="", step=1))
        empty_view = reader_service.get_thread(thread_id)
        assert assistant_blocks(empty_view) == assistant_blocks(new)
        assert empty_view["last_seq"] == 3
        (empty,) = replay_frames(reader_service, thread_id, 2)
        assert (empty["text"], empty["step"], state.steps) == ("", 1, 2)


@pytest.mark.parametrize("failure", ["write", "commit"])
def test_token_delta_rollback_keeps_live_state_and_terminal_text(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, failure: str,
) -> None:
    service, store, _provider = make_service(tmp_path, [])
    with store, ChatStore(store.path) as reader:
        state = make_live_text_state(service)
        thread_id, message_id = state.thread_id, state.assistant_id
        store.create_turn(
            turn_id=state.turn["id"], thread_id=thread_id, user_message_id=state.user_id,
            assistant_message_id=message_id, client_turn_id="ct-live",
            budget={},
        )
        service._handle_kernel_event(state, TokenDelta(text="saved", step=1))
        alias = service._live_blocks[message_id]
        old_tail = alias[-1]
        _, generation = service.bus.watch(thread_id)
        write_blocks = store._write_blocks

        store._conn.execute(
            "CREATE TABLE deferred_test (thread_id TEXT REFERENCES threads(id) "
            "DEFERRABLE INITIALLY DEFERRED)"
        )

        def write_then_fail(id_: str, blocks: Sequence[dict]) -> None:
            write_blocks(id_, blocks)
            if failure == "write":
                raise sqlite3.OperationalError("block write failed")
            store._conn.execute("INSERT INTO deferred_test VALUES ('missing')")

        with monkeypatch.context() as patch:
            patch.setattr(store, "_write_blocks", write_then_fail)
            error, match = (
                (sqlite3.OperationalError, "block write failed")
                if failure == "write" else (sqlite3.IntegrityError, "FOREIGN KEY")
            )
            with pytest.raises(error, match=match):
                service._handle_kernel_event(state, TokenDelta(text=" discarded", step=3))

        assert reader.last_seq(thread_id) == 1
        assert not store._conn.in_transaction
        assert reader.get_blocks(message_id) == [{"type": "text", "text": "saved"}]
        assert service.bus.watch(thread_id)[1] == generation
        assert state.blocks is alias
        assert old_tail == {"type": "text", "text": "saved"}
        assert alias == [old_tail]
        assert (state.steps, state.text_open) == (1, True)

        service._finalize(state, "error", duration_ms=0)
        assert reader.get_blocks(message_id) == [{"type": "text", "text": "saved"}]
        replayed = replay_frames(service, thread_id, 1)
        assert [(event["seq"], event["type"], event["steps"]) for event in replayed] == [
            (2, "turn_finished", 1)
        ]


def test_late_approval_projection_cannot_hide_a_committed_token(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    service, store, _provider = make_service(tmp_path, [])
    with store, ChatStore(store.path) as reader:
        state = make_live_text_state(service)
        thread_id, message_id = state.thread_id, state.assistant_id
        turn_id = state.turn["id"]
        store.create_turn(
            turn_id=turn_id, thread_id=thread_id, user_message_id=state.user_id,
            assistant_message_id=message_id, client_turn_id="ct-live", budget={},
        )
        card = store.save_approval({
            "id": "apr_late", "thread_id": thread_id, "turn_id": turn_id,
            "status": "pending",
        })
        state.blocks.append({"type": "approval", "approval": card})
        service._handle_kernel_event(state, TokenDelta(text="saved", step=1))

        token_committed = threading.Event()
        allow_alias_install = threading.Event()
        approval_checkpoint = threading.Event()
        transaction = store.transaction
        token_thread: threading.Thread | None = None
        approval_thread: threading.Thread | None = None

        @contextmanager
        def pause_after_commit(*args: Any, **kwargs: Any) -> Iterator[None]:
            with transaction(*args, **kwargs):
                yield
            if threading.current_thread() is token_thread and not store._conn.in_transaction:
                token_committed.set()
                assert allow_alias_install.wait(5), "token alias install was not released"

        def token() -> None:
            nonlocal token_thread
            token_thread = threading.current_thread()
            service._handle_kernel_event(state, TokenDelta(text=" and kept", step=2))

        def resolve() -> tuple[dict[str, Any], bool]:
            nonlocal approval_thread
            approval_thread = threading.current_thread()
            try:
                return service._record_resolution(None, card["id"], "expired", executed=False)
            finally:
                approval_checkpoint.set()

        def snapshot() -> tuple[int, str, str]:
            _, messages, seq, _ = reader.snapshot(thread_id)
            blocks = next(msg["blocks"] for msg in messages if msg["id"] == message_id)
            approval, text = blocks
            return seq, text["text"], approval["approval"]["status"]

        monkeypatch.setattr(store, "transaction", pause_after_commit)
        projection_lock = getattr(service, "_projection_lock", None)
        if projection_lock is not None:
            class ObserveContention:
                def __enter__(self) -> None:
                    if threading.current_thread() is approval_thread:
                        if projection_lock.acquire(blocking=False):
                            return
                        # Resolution has attempted the lock but cannot have
                        # looked up the live alias; let the token install it.
                        approval_checkpoint.set()
                    projection_lock.acquire()

                def __exit__(self, *_exc: object) -> None:
                    projection_lock.release()

            monkeypatch.setattr(service, "_projection_lock", ObserveContention())

        with ThreadPoolExecutor(max_workers=2) as workers:
            token_result = workers.submit(token)
            try:
                assert token_committed.wait(5), "token did not finish its SQL commit"
                trace = [snapshot()]
                assert state.blocks[-1]["text"] == "saved"
                resolution = workers.submit(resolve)
                assert approval_checkpoint.wait(5), "approval did not contend or finish"
                trace.append(snapshot())
            finally:
                allow_alias_install.set()
            token_result.result(timeout=5)
            updated, applied = resolution.result(timeout=5)

        trace.append(snapshot())
        assert (updated["status"], applied) == ("expired", True)
        assert replay_frames(ChatService(store=reader, model=MODEL), thread_id, trace[-1][0]) == []
        assert trace == [
            (2, "saved and kept", "pending"),
            (2, "saved and kept", "pending"),
            (3, "saved and kept", "expired"),
        ], f"(snapshot seq, text, approval) before/during/after alias install: {trace!r}"


def test_approval_resolution_commits_card_and_transcript_together(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    service, store, _provider = make_service(tmp_path, [])
    with store, ChatStore(store.path) as reader:
        state = make_live_text_state(service)
        thread_id, message_id = state.thread_id, state.assistant_id
        turn_id = state.turn["id"]
        store.create_turn(
            turn_id=turn_id, thread_id=thread_id, user_message_id=state.user_id,
            assistant_message_id=message_id, client_turn_id="ct-live", budget={},
        )
        card = store.save_approval({
            "id": "apr_pair", "thread_id": thread_id, "turn_id": turn_id,
            "status": "pending",
        })
        state.blocks.append({"type": "approval", "approval": card})
        service._handle_kernel_event(state, TokenDelta(text="ready", step=1))

        transition_done = threading.Event()
        allow_update = threading.Event()
        original_transition = store.transition_approval

        def pause_after_transition(*args: Any, **kwargs: Any) -> Any:
            updated = original_transition(*args, **kwargs)
            transition_done.set()
            assert allow_update.wait(5), "reader did not release the resolution"
            return updated

        def resolve() -> tuple[dict[str, Any], bool]:
            return service._record_resolution(
                None, card["id"], "expired", executed=False,
            )

        def observed_pair() -> tuple[str, str]:
            _, messages, _, _ = reader.snapshot(thread_id)
            blocks = next(msg["blocks"] for msg in messages if msg["id"] == message_id)
            block = next(
                item for item in blocks
                if item.get("type") == "approval"
                and item["approval"]["id"] == card["id"]
            )
            return block["approval"]["status"], reader.get_approval(card["id"])["status"]

        monkeypatch.setattr(store, "transition_approval", pause_after_transition)
        with ThreadPoolExecutor(max_workers=1) as workers:
            resolution = workers.submit(resolve)
            try:
                assert transition_done.wait(5), "approval transition did not finish"
                # A second connection must see either the old pair or both
                # writes. A mismatched pair means the two commits split.
                during = observed_pair()
            finally:
                allow_update.set()
            updated, applied = resolution.result(timeout=5)
        after = observed_pair()

        assert (updated["status"], applied) == ("expired", True)
        assert during in {("pending", "pending"), ("expired", "expired")}, (
            f"snapshot paired a split commit: {during!r}"
        )
        assert after == ("expired", "expired")


@pytest.mark.parametrize("entry", ["token", "approval"])
def test_projection_rejects_nested_write_before_lock_acquisition(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, entry: str,
) -> None:
    service, store, _provider = make_service(tmp_path, [])
    with store, ChatStore(store.path) as reader:
        state = make_live_text_state(service)
        thread_id = state.thread_id
        service._handle_kernel_event(state, TokenDelta(text="saved", step=1))
        card = store.save_approval({"id": "apr_nested", "thread_id": thread_id})
        _, generation = service.bus.watch(thread_id)
        projection_lock = service._projection_lock
        store_contended = threading.Event()
        nested_caller = threading.get_ident()

        def competing_writer() -> None:
            with projection_lock:
                acquired = store._lock.acquire(blocking=False)
                if acquired:
                    store._lock.release()
                assert not acquired, "nested caller was not holding the store lock"
                store_contended.set()
                with store.transaction():
                    pass

        class RejectInverseAttempt:
            def __enter__(self) -> None:
                if threading.get_ident() == nested_caller:
                    # Raise here on red rather than actually deadlocking.
                    pytest.fail("nested caller attempted the projection lock while holding the store")
                projection_lock.acquire()

            def __exit__(self, *_exc: object) -> None:
                projection_lock.release()

        monkeypatch.setattr(service, "_projection_lock", RejectInverseAttempt())
        with ThreadPoolExecutor(max_workers=1) as workers:
            with store.transaction():
                competitor = workers.submit(competing_writer)
                assert store_contended.wait(5), "competing writer did not contend for the store"
                with pytest.raises(RuntimeError, match="outermost"):
                    if entry == "token":
                        service._handle_kernel_event(state, TokenDelta(text=" discarded", step=2))
                    else:
                        service._record_resolution(None, card["id"], "expired", executed=False)
                assert store._conn.in_transaction
                assert store.last_seq(thread_id) == 1
            competitor.result(timeout=5)
        assert reader.last_seq(thread_id) == 1
        assert reader.get_approval(card["id"])["status"] == "pending"
        assert reader.get_blocks(state.assistant_id) == [{"type": "text", "text": "saved"}]
        assert state.blocks == [{"type": "text", "text": "saved"}]
        assert (state.steps, state.text_open) == (1, True)
        assert service.bus.watch(thread_id)[1] == generation


def test_tool_call_opens_a_card_and_text_continues_after_it(tmp_path: Path) -> None:
    async def executor(call: object) -> dict:
        return {
            "ok": True,
            "skill": "web.search",
            "tool": "web.search",
            "duration_ms": 1,
            "output": {
                "query": "GPU cloud pricing",
                "backend": "stub",
                "results": [
                    {"title": "A", "url": "https://a.example/1", "snippet": "one"},
                    {"title": "B", "url": "https://b.example/2", "snippet": "two"},
                ],
            },
        }

    scripts = [
        tool_script("web.search", {"query": "GPU cloud pricing"}),
        text_script("Found two."),
    ]
    service, store, _provider = make_service(
        tmp_path, scripts, tool_executor_factory=executor_factory(executor)
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "search")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            assert [block["type"] for block in blocks] == ["tool_call", "text"]
            card = blocks[0]
            assert card["tool"] == "web.search"
            assert card["label"] == "Web search"
            assert card["summary"] == "GPU cloud pricing"
            assert card["status"] == "done"
            assert card["detail"]["result_summary"] == "2 results"
            assert blocks[1]["text"] == "Found two."

            sources = store.get_message(payload["assistant_message_id"])["sources"]
            assert [source["url"] for source in sources] == [
                "https://a.example/1",
                "https://b.example/2",
            ]
            assert "sources_ready" in event_types(store, thread["id"])

        asyncio.run(scenario())
    finally:
        store.close()


def test_budget_comes_from_the_kernel_loop(tmp_path: Path) -> None:
    async def executor(call: object) -> dict:
        return {"ok": True, "output": {}}

    scripts = [tool_script("stub.tool", {"n": 1}), text_script("never")]
    service, store, _provider = make_service(
        tmp_path,
        scripts,
        budget=TurnBudget(max_steps=1, max_tool_calls=1),
        tool_executor_factory=executor_factory(executor),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "go")
            events = store.events_after(thread["id"])
            error = next(event for event in events if event["type"] == "error")
            assert error["code"] == "turn_budget_exceeded"
            assert error["details"] == {"limit": "max_steps"}
            assert error["message"] == "That answer got too long."
            finished = events[-1]
            assert finished["reason"] == "budget"
            assert finished["message_status"] == "error"
            assert store.get_message(payload["assistant_message_id"])["status"] == "error"

        asyncio.run(scenario())
    finally:
        store.close()


def _schedule_request(call: object) -> ApprovalRequest:
    now = datetime.now(timezone.utc)
    arguments = dict(call.arguments)  # type: ignore[attr-defined]
    return ApprovalRequest(
        skill="schedule.create",
        tool="schedule.create",
        arguments=arguments,
        argument_hash="sha256:abc",
        effects=("write",),
        scopes={"paths": ("${WORKSPACE}/var/scheduler/**",), "hosts": (), "repos": ()},
        manifest_version="1.0",
        requested_at=now.isoformat(),
        expires_at=(now + timedelta(seconds=600)).isoformat(),
    )


@pytest.mark.parametrize("contended_lock", ["projection", "sqlite"])
def test_skill_approval_expiring_while_consume_waits_never_dispatches(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, contended_lock: str,
) -> None:
    before = datetime(2026, 10, 29, 9, 0, 0, 123456, tzinfo=timezone.utc)
    now = before
    executions: list[bool] = []
    with ChatStore(tmp_path / "chat.db") as store, ChatStore(tmp_path / "chat.db") as writer:
        service = ChatService(store=store, model=MODEL, now=lambda: now, approval_ttl_seconds=60)
        state = make_live_text_state(service)
        executor = _approval_factory(executions)(service._approval_hook(state))
        call = ToolCall("call_expiring", "schedule.create", {})
        waiter_ready = threading.Event()
        start_consume = threading.Event()
        contended = threading.Event()
        original_wait = service._wait_for_decision

        async def gate_after_decision(
            state: chat_service._TurnState, waiter: asyncio.Event, timeout: float,
        ) -> bool:
            waiter_ready.set()
            stopped = await asyncio.wait_for(original_wait(state, waiter, timeout), timeout=5)
            assert await asyncio.to_thread(start_consume.wait, 5), "consume was not released"
            return stopped

        monkeypatch.setattr(service, "_wait_for_decision", gate_after_decision)
        projection_lock = service._projection_lock

        class ObserveProjectionContention:
            def __enter__(self) -> None:
                if projection_lock.acquire(blocking=False):
                    return
                contended.set()
                projection_lock.acquire()

            def __exit__(self, *_exc: object) -> None:
                projection_lock.release()

        with ThreadPoolExecutor(max_workers=1) as workers:
            consume = workers.submit(lambda: asyncio.run(executor.execute(call)))
            try:
                assert waiter_ready.wait(5), "the skill did not request approval"
                (pending,) = store.list_approvals(status="pending")
                approved = service.decide(pending["id"], "approve")["approval"]
                assert approved["status"] == "approved"
                expires = datetime.fromisoformat(approved["expires_at"])
                assert before < expires
                if contended_lock == "projection":
                    monkeypatch.setattr(service, "_projection_lock", ObserveProjectionContention())
                    wait_lock = projection_lock
                else:
                    def observe_sql(statement: str) -> None:
                        if statement == "BEGIN IMMEDIATE":
                            contended.set()

                    store._conn.set_trace_callback(observe_sql)
                    wait_lock = writer.transaction()
                with wait_lock:
                    start_consume.set()
                    assert contended.wait(3), "consume did not reach the contended lock"
                    now = expires  # Equality, with fractional seconds, is expired.
            finally:
                start_consume.set()
            result = consume.result(timeout=5)
        store._conn.set_trace_callback(None)

        assert result["ok"] is False, "the expired approval released the handler"
        assert executions == [False]
        settled = store.get_approval(approved["id"])
        assert settled["status"] == "expired"
        assert settled["decided_at"] == "2026-10-29T09:01:00.123456Z"
        assert settled["consumed_at"] is None
        resolved = [
            (event["status"], event["executed"])
            for event in store.events_after(state.thread_id)
            if event["type"] == "approval_resolved"
        ]
        assert resolved == [("approved", False), ("expired", False)]


@pytest.mark.parametrize("invalid_authority", ["expiry", "digest"])
def test_skill_approval_guard_miss_only_allows_nonexecuting_cleanup(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, invalid_authority: str,
) -> None:
    executions: list[bool] = []
    with ChatStore(tmp_path / "chat.db") as store:
        service = ChatService(store=store, model=MODEL, approval_ttl_seconds=60)
        state = make_live_text_state(service)
        call = ToolCall("call_guard_miss", "schedule.create", {})
        service._handle_kernel_event(
            state, ToolCallStarted(call.call_id, call.name, call.arguments, step=1)
        )
        executor = _approval_factory(executions)(service._approval_hook(state))

        async def approve_before_consume(
            _state: chat_service._TurnState, _waiter: asyncio.Event, _timeout: float,
        ) -> bool:
            (pending,) = store.list_approvals(status="pending")
            approved = service.decide(pending["id"], "approve")["approval"]
            assert approved["status"] == "approved"
            if invalid_authority == "expiry":
                with store.transaction():
                    store._conn.execute(
                        "UPDATE approvals SET expires_at = 'invalid' WHERE id = ?", (approved["id"],)
                    )
            return False

        if invalid_authority == "digest":
            transition = store.transition_approval

            def replace_digest_before_transition(
                approval_id: str, status: str, **kwargs: Any,
            ) -> dict | None:
                if status == "consumed":
                    card = store.get_approval(approval_id)
                    store.save_approval({**card, "arguments_digest": "changed"})
                return transition(approval_id, status, **kwargs)

            monkeypatch.setattr(store, "transition_approval", replace_digest_before_transition)

        monkeypatch.setattr(service, "_wait_for_decision", approve_before_consume)
        result = asyncio.run(executor.execute(call))
        assert result["ok"] is False
        assert executions == [False]
        (unspent,) = store.list_approvals()
        assert unspent["status"] == "approved"
        service._handle_kernel_event(
            state, ToolCallFinished(call.call_id, call.name, False, 0, 1, error=result["error"])
        )
        assert store.get_approval(unspent["id"])["status"] == "consumed"
        resolved = [
            (event["status"], event["executed"])
            for event in store.events_after(state.thread_id)
            if event["type"] == "approval_resolved"
        ]
        assert resolved == [("approved", False), ("consumed", False)]


def test_approval_blocks_the_turn_then_runs_once(tmp_path: Path) -> None:
    executions: list[str] = []

    def factory(hook: object) -> CallableToolExecutor:
        async def executor(call: object) -> dict:
            allowed = await hook(_schedule_request(call))  # type: ignore[operator]
            if not allowed:
                return {"ok": False, "error": {"code": "approval_denied"}}
            executions.append(call.call_id)  # type: ignore[attr-defined]
            return {
                "ok": True,
                "output": {"task_id": "task_1", "status": "scheduled", "next_run_at": "soon"},
            }

        return CallableToolExecutor(executor)

    scripts = [
        tool_script(
            "schedule.create",
            {
                "title": "Weekday summary",
                "prompt": "summarize",
                "schedule": {"kind": "cron", "expr": "0 8 * * 1-5"},
                "timezone": "Europe/Berlin",
            },
        ),
        text_script("Scheduled."),
    ]
    service, store, _provider = make_service(tmp_path, scripts, tool_executor_factory=factory)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload, _created = await service.send(
                thread["id"], text="schedule it", client_turn_id="ct-approval"
            )
            pending = await wait_until(lambda: store.list_approvals(status="pending"))
            card = pending[0]
            assert card["source"] == "skill"
            assert card["status"] == "pending"
            assert card["effects"] == ["write"]
            assert "change something in your workspace" in card["rationale"]
            assert executions == []

            result = service.decide(card["id"], "approve")
            assert result["executed"] is False
            await service.wait_for_turn(payload["turn_id"])

            assert executions == ["call_1"]
            settled = store.get_approval(card["id"])
            assert settled["status"] == "consumed"
            assert settled["consumed_at"] is not None
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            tool = next(block for block in blocks if block["type"] == "tool_call")
            approval = next(block for block in blocks if block["type"] == "approval")
            assert tool["status"] == "done"
            assert tool["approval_id"] == card["id"]
            assert approval["approval"]["status"] == "consumed"

            resolved = [
                event
                for event in store.events_after(thread["id"])
                if event["type"] == "approval_resolved"
            ]
            assert [event["status"] for event in resolved] == ["approved", "consumed"]
            assert resolved[-1]["executed"] is True

        asyncio.run(scenario())
    finally:
        store.close()


def test_denial_blocks_the_card_and_never_runs_the_handler(tmp_path: Path) -> None:
    executions: list[str] = []

    def factory(hook: object) -> CallableToolExecutor:
        async def executor(call: object) -> dict:
            allowed = await hook(_schedule_request(call))  # type: ignore[operator]
            executions.append(str(call.call_id))  # type: ignore[attr-defined]
            if not allowed:
                return {"ok": False, "error": {"code": "approval_denied"}}
            return {"ok": True, "output": {}}

        return CallableToolExecutor(executor)

    scripts = [tool_script("schedule.create", {"title": "x", "prompt": "y",
                                               "schedule": {"kind": "cron", "expr": "* * * * *"},
                                               "timezone": "UTC"}), text_script("Understood.")]
    service, store, _provider = make_service(tmp_path, scripts, tool_executor_factory=factory)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload, _created = await service.send(
                thread["id"], text="schedule", client_turn_id="ct-deny"
            )
            pending = await wait_until(lambda: store.list_approvals(status="pending"))
            service.decide(pending[0]["id"], "deny", "not now")
            await service.wait_for_turn(payload["turn_id"])

            assert store.get_approval(pending[0]["id"])["status"] == "denied"
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            tool = next(block for block in blocks if block["type"] == "tool_call")
            assert tool["status"] == "blocked"
            assert executions == ["call_1"]  # the hook resumed, the handler did not run

        asyncio.run(scenario())
    finally:
        store.close()


def test_approval_decisions_are_idempotent_and_conflicts_are_rejected(
    tmp_path: Path,
) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        card = {
            "id": "apr_manual",
            "thread_id": thread["id"],
            "turn_id": None,
            "call_id": None,
            "source": "skill",
            "status": "pending",
            "requested_at": "2026-10-29T09:00:00Z",
            "expires_at": "2099-01-01T00:00:00Z",
            "effects": ["write"],
        }
        store.save_approval(card)

        first = service.decide("apr_manual", "approve")
        assert first["approval"]["status"] == "approved"
        again = service.decide("apr_manual", "approve")
        assert again["idempotent"] is True
        with pytest.raises(ChatErrorType) as conflict:
            service.decide("apr_manual", "deny")
        assert conflict.value.status == 409
        assert conflict.value.code == "not_approved"
        assert store.get_approval("apr_manual")["status"] == "approved"

        unknown = service.decide
        with pytest.raises(ChatErrorType) as missing:
            unknown("apr_missing", "approve")
        assert missing.value.status == 404
    finally:
        store.close()


def test_concurrent_decisions_have_exactly_one_winner(tmp_path: Path) -> None:
    """Two tabs pressing Approve/Deny must not both win (§7.4)."""

    service, store, _provider = make_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        for round_index in range(10):
            approval_id = f"apr_race{round_index}"
            store.save_approval(
                {
                    "id": approval_id,
                    "thread_id": thread["id"],
                    "turn_id": None,
                    "call_id": None,
                    "source": "skill",
                    "status": "pending",
                    "requested_at": "2026-10-29T09:00:00Z",
                    "expires_at": "2099-01-01T00:00:00Z",
                    "effects": ["write"],
                }
            )
            barrier = threading.Barrier(3)
            outcomes: list[tuple[str, str]] = []

            def worker(decision: str) -> None:
                barrier.wait()
                try:
                    service.decide(approval_id, decision)
                except ChatErrorType as exc:
                    outcomes.append((decision, exc.code))
                else:
                    outcomes.append((decision, "ok"))

            threads = [
                threading.Thread(target=worker, args=("approve",)),
                threading.Thread(target=worker, args=("deny",)),
            ]
            for item in threads:
                item.start()
            barrier.wait()
            for item in threads:
                item.join()

            codes = [code for _decision, code in outcomes]
            assert codes.count("ok") == 1
            assert all(code in {"ok", "not_approved"} for code in codes)
            winner, _code = next(
                (decision, code) for decision, code in outcomes if code == "ok"
            )
            expected = "approved" if winner == "approve" else "denied"
            assert store.get_approval(approval_id)["status"] == expected

            resolved = [
                event
                for event in store.events_after(thread["id"])
                if event["type"] == "approval_resolved"
                and event["approval_id"] == approval_id
            ]
            assert [event["status"] for event in resolved] == [expected]
    finally:
        store.close()


def test_a_late_approve_cannot_resurrect_a_consumed_approval(tmp_path: Path) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        store.save_approval(
            {
                "id": "apr_done",
                "thread_id": thread["id"],
                "turn_id": None,
                "call_id": None,
                "source": "skill",
                "status": "pending",
                "requested_at": "2026-10-29T09:00:00Z",
                "expires_at": "2099-01-01T00:00:00Z",
                "effects": ["write"],
            }
        )
        assert service.decide("apr_done", "approve")["approval"]["status"] == "approved"
        store.set_approval_status(
            "apr_done", "consumed", consumed_at="2026-10-29T09:05:00Z"
        )
        with pytest.raises(ChatErrorType) as used:
            service.decide("apr_done", "approve")
        assert used.value.status == 409
        assert used.value.code == "already_used"
        assert store.get_approval("apr_done")["status"] == "consumed"
    finally:
        store.close()


def test_hard_cancel_defers_while_an_approval_is_in_flight(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Stop may not hard-cancel a turn that is waiting on a human (§5.3)."""

    service, store, _provider = make_service(tmp_path, [text_script("ok")])
    monkeypatch.setattr(chat_service, "_HARD_CANCEL_DELAY", 0.0)
    monkeypatch.setattr(chat_service, "_HARD_CANCEL_RETRY", 0.01)

    class FakeTask:
        def __init__(self) -> None:
            self.cancelled = False

        def done(self) -> bool:
            return False

        def cancel(self) -> None:
            self.cancelled = True

    try:

        async def scenario() -> None:
            task = FakeTask()
            service._waiting_approval["turn_wait"] = "apr_wait"  # noqa: SLF001
            service._arm_hard_cancel("turn_wait", task)  # type: ignore[arg-type]  # noqa: SLF001
            await asyncio.sleep(0.05)
            assert task.cancelled is False

            service._waiting_approval.pop("turn_wait")  # noqa: SLF001
            await asyncio.sleep(0.05)
            assert task.cancelled is True

        asyncio.run(scenario())
    finally:
        store.close()


def _approval_factory(
    executions: list[bool],
) -> Callable[[Callable[[ApprovalRequest], Awaitable[bool]]], CallableToolExecutor]:
    def factory(hook: Callable[[ApprovalRequest], Awaitable[bool]]) -> CallableToolExecutor:
        async def executor(call: object) -> dict:
            allowed = await hook(_schedule_request(call))
            executions.append(bool(allowed))
            if not allowed:
                return {"ok": False, "error": {"code": "approval_denied"}}
            return {"ok": True, "output": {}}

        return CallableToolExecutor(executor)

    return factory


def _schedule_scripts() -> list[list[object]]:
    return [
        tool_script(
            "schedule.create",
            {
                "title": "x",
                "prompt": "y",
                "schedule": {"kind": "cron", "expr": "* * * * *"},
                "timezone": "UTC",
            },
        ),
        text_script("done"),
    ]


def test_stop_during_an_approval_ends_the_turn_and_expires_the_card(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Cooperative Stop: the card is closed, so nothing is left decidable."""

    executions: list[bool] = []
    service, store, _provider = make_service(
        tmp_path,
        _schedule_scripts(),
        tool_executor_factory=_approval_factory(executions),
        approval_ttl_seconds=600,
    )
    monkeypatch.setattr(chat_service, "_HARD_CANCEL_DELAY", 5.0)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload, _created = await service.send(
                thread["id"], text="schedule", client_turn_id="ct-stop-approval"
            )
            pending = await wait_until(lambda: store.list_approvals(status="pending"))
            approval_id = pending[0]["id"]
            await service.stop(payload["turn_id"])
            await service.wait_for_turn(payload["turn_id"], timeout=3)

            turn = store.get_turn(payload["turn_id"])
            assert turn["reason"] == "cancelled"
            card = store.get_approval(approval_id)
            assert card["status"] == "expired"
            assert True not in executions  # the handler never ran
            with pytest.raises(ChatErrorType) as late:
                service.decide(approval_id, "approve")
            assert late.value.status == 409
            assert late.value.code == "expired"
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            tool = next(block for block in blocks if block["type"] == "tool_call")
            assert tool["status"] == "expired"

        asyncio.run(scenario())
    finally:
        store.close()


def test_stop_after_approve_spends_the_card_without_running_it(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Approved-then-stopped must never stay ``approved`` and never execute."""

    executions: list[bool] = []
    service, store, _provider = make_service(
        tmp_path,
        _schedule_scripts(),
        tool_executor_factory=_approval_factory(executions),
        approval_ttl_seconds=600,
    )
    monkeypatch.setattr(chat_service, "_HARD_CANCEL_DELAY", 5.0)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload, _created = await service.send(
                thread["id"], text="schedule", client_turn_id="ct-stop-approved"
            )
            pending = await wait_until(lambda: store.list_approvals(status="pending"))
            approval_id = pending[0]["id"]
            decided = service.decide(approval_id, "approve")
            assert decided["approval"]["status"] == "approved"

            await service.stop(payload["turn_id"])
            await service.wait_for_turn(payload["turn_id"], timeout=3)

            assert store.get_turn(payload["turn_id"])["reason"] == "cancelled"
            card = store.get_approval(approval_id)
            assert card["status"] == "consumed"
            assert card["consumed_at"] is not None
            assert True not in executions  # approved, but nothing ran

            with pytest.raises(ChatErrorType) as late:
                service.decide(approval_id, "approve")
            assert late.value.status == 409
            assert late.value.code == "already_used"

        asyncio.run(scenario())
    finally:
        store.close()


def test_concurrent_stop_wins_before_approval_consume_and_blocks_egress(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Stop between approval wakeup and consume must spend, not execute, once."""

    executions: list[bool] = []
    service, store, _provider = make_service(
        tmp_path,
        _schedule_scripts(),
        tool_executor_factory=_approval_factory(executions),
        approval_ttl_seconds=600,
    )
    monkeypatch.setattr(chat_service, "_HARD_CANCEL_DELAY", 5.0)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            decision_woke_waiter = asyncio.Event()
            release_consume = asyncio.Event()
            original_wait = service._wait_for_decision

            async def pause_before_consume(state: object, waiter: object, timeout: float) -> bool:
                stopped = await original_wait(state, waiter, timeout)  # type: ignore[arg-type]
                decision_woke_waiter.set()
                await release_consume.wait()
                return stopped

            monkeypatch.setattr(service, "_wait_for_decision", pause_before_consume)
            payload, _created = await service.send(
                thread["id"], text="schedule", client_turn_id="ct-stop-approve-race"
            )
            pending = await wait_until(lambda: store.list_approvals(status="pending"))
            approval_id = pending[0]["id"]

            # Approval wakes the turn, but a gate holds it before the final
            # cancel-check/consume. Stop then deterministically wins that gate.
            decision = await asyncio.to_thread(service.decide, approval_id, "approve")
            assert decision["approval"]["status"] == "approved"
            await asyncio.wait_for(decision_woke_waiter.wait(), timeout=2)
            await service.stop(payload["turn_id"])
            release_consume.set()
            await service.wait_for_turn(payload["turn_id"], timeout=3)

            assert store.get_turn(payload["turn_id"])["reason"] == "cancelled"
            consumed = store.get_approval(approval_id)
            assert consumed["status"] == "consumed"
            assert consumed["consumed_at"] is not None
            assert True not in executions  # the handler / guarded egress never ran
            with pytest.raises(ChatErrorType) as repeated:
                service.decide(approval_id, "approve")
            assert repeated.value.status == 409
            assert repeated.value.code == "already_used"

        asyncio.run(scenario())
    finally:
        store.close()


def test_exec_approval_never_stores_a_secret_in_its_command(tmp_path: Path) -> None:
    secret = "ghp_live_authorization_value_123"
    service, store, _provider = make_service(
        tmp_path, [text_script("ok")], secrets={"GITHUB_TOKEN": secret}
    )
    try:
        thread = service.create_thread()
        card = service.open_exec_approval(
            thread_id=thread["id"],
            turn_id=None,
            call_id="call_exec",
            tool="shell.exec",
            command=[
                "curl",
                "-H",
                f"Authorization: Bearer {secret}",
                "https://api.github.test/user",
            ],
        )

        stored = store.get_approval(card["id"])
        assert stored is not None
        assert secret not in json.dumps(stored)
        assert stored["command"][2] == "Authorization: Bearer [redacted]"
        assert stored["arguments"]["command"][2] == "Authorization: Bearer [redacted]"
        assert secret not in stored["summary"]
        assert secret not in json.dumps(store.events_after(thread["id"]))
        # KEL-7 still holds the real argv: redaction is display, not execution.
        assert secret in service.approvals.get(card["id"]).command[2]
    finally:
        store.close()


def test_skill_approval_never_stores_a_secret_from_its_arguments(
    tmp_path: Path,
) -> None:
    secret = "schedule-secret-value-777"
    executions: list[bool] = []
    service, store, _provider = make_service(
        tmp_path,
        [
            tool_script(
                "schedule.create",
                {
                    "title": "x",
                    "prompt": f"call with {secret}",
                    "schedule": {"kind": "cron", "expr": "* * * * *"},
                    "timezone": "UTC",
                },
            ),
            text_script("done"),
        ],
        secrets={"DEMO_TOKEN": secret},
        tool_executor_factory=_approval_factory(executions),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload, _created = await service.send(
                thread["id"], text="schedule", client_turn_id="ct-secret-approval"
            )
            pending = await wait_until(lambda: store.list_approvals(status="pending"))
            card = pending[0]
            assert secret not in json.dumps(card)
            assert secret not in json.dumps(store.events_after(thread["id"]))
            assert secret not in json.dumps(
                store.get_message(payload["assistant_message_id"])["blocks"]
            )

            service.decide(card["id"], "deny")
            await service.wait_for_turn(payload["turn_id"], timeout=3)
            assert executions == [False]

        asyncio.run(scenario())
    finally:
        store.close()


def test_expired_approval_cannot_be_decided(tmp_path: Path) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        store.save_approval(
            {
                "id": "apr_old",
                "thread_id": thread["id"],
                "turn_id": None,
                "call_id": None,
                "source": "skill",
                "status": "pending",
                "requested_at": "2020-01-01T00:00:00Z",
                "expires_at": "2020-01-01T00:10:00Z",
                "effects": ["write"],
            }
        )
        with pytest.raises(ChatErrorType) as expired:
            service.decide("apr_old", "approve")
        assert expired.value.status == 409
        assert expired.value.code == "expired"
        assert store.get_approval("apr_old")["status"] == "expired"
    finally:
        store.close()


class _SlowProvider:
    async def stream(self, request: object) -> object:
        yield TextDelta("partial ")
        await asyncio.sleep(10)
        yield TextDelta("never")
        yield StreamEnd("stop")


def test_stop_preserves_partial_text_and_closes_the_turn(tmp_path: Path) -> None:
    store = ChatStore(tmp_path / "chat.db")
    service = ChatService(
        store=store,
        provider=_SlowProvider(),
        model="nvidia/nemotron-3.5-super-vl",
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload, created = await service.send(
                thread["id"], text="go", client_turn_id="ct-stop"
            )
            assert created is True
            await asyncio.sleep(0.02)
            result = await service.stop(payload["turn_id"])
            assert result["status"] == "stopping"
            await service.wait_for_turn(payload["turn_id"], timeout=3)

            assistant = store.get_message(payload["assistant_message_id"])
            assert assistant["status"] == "stopped"
            assert assistant["blocks"] == [{"type": "text", "text": "partial "}]
            turn = store.get_turn(payload["turn_id"])
            assert turn["state"] == "finished"
            assert turn["reason"] == "cancelled"
            finished = [
                event
                for event in store.events_after(thread["id"])
                if event["type"] == "turn_finished"
            ]
            assert finished[-1]["message_status"] == "stopped"
            assert finished[-1]["reason"] == "cancelled"

            with pytest.raises(ChatErrorType) as not_running:
                await service.stop(payload["turn_id"])
            assert not_running.value.status == 409

        asyncio.run(scenario())
    finally:
        store.close()


def test_retry_reuses_the_user_message_without_duplicating_it(tmp_path: Path) -> None:
    failing = [
        TextDelta("par"),
        ProviderFailure("provider_timeout", "timed out", retryable=True),
    ]
    scripts = [failing, text_script("recovered")]
    service, store, _provider = make_service(tmp_path, scripts)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "question")
            assert store.get_turn(payload["turn_id"])["reason"] == "error"
            before = len(store.list_messages(thread["id"])[0])

            retried = await service.retry(payload["turn_id"])
            await service.wait_for_turn(retried["turn_id"])
            assert retried["retry_of"] == payload["turn_id"]
            messages = store.list_messages(thread["id"])[0]
            assert len(messages) == before + 1  # only a new assistant message
            assert len([message for message in messages if message["role"] == "user"]) == 1
            old = store.get_message(payload["assistant_message_id"])
            assert old["superseded_by"] == retried["turn_id"]
            assert store.get_turn(retried["turn_id"])["reason"] == "stop"

        asyncio.run(scenario())
    finally:
        store.close()


@pytest.mark.parametrize("reason", ["cancelled", "budget", "error", "interrupted"])
def test_retry_is_allowed_for_every_turn_reason_that_ends_in_a_retryable_status(
    tmp_path: Path, reason: str
) -> None:
    """CHAT_SPEC §5.4: error, stopped (client Stop) and interrupted may retry.

    A turn stores the *reason* (``cancelled``, ``budget``, ...), and the
    message status derived from it decides retryability.
    """

    service, store, _provider = make_service(
        tmp_path, [text_script("first"), text_script("second")]
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "question")
            store.update_turn(payload["turn_id"], state="finished", reason=reason)

            retried = await service.retry(payload["turn_id"])
            await service.wait_for_turn(retried["turn_id"])
            assert retried["retry_of"] == payload["turn_id"]
            assert retried["turn_id"] != payload["turn_id"]

        asyncio.run(scenario())
    finally:
        store.close()


@pytest.mark.parametrize("reason", ["stop", "length", "stopped", "bogus"])
def test_retry_is_refused_for_completed_or_unknown_reasons(
    tmp_path: Path, reason: str
) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("first")])
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "question")
            store.update_turn(payload["turn_id"], state="finished", reason=reason)

            with pytest.raises(ChatErrorType) as refused:
                await service.retry(payload["turn_id"])
            assert refused.value.code == "turn_not_retryable"
            assert refused.value.status == 409

        asyncio.run(scenario())
    finally:
        store.close()


def test_retry_rejects_a_non_latest_or_unfinished_turn(tmp_path: Path) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("one"), text_script("two")])
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            first = await send_and_wait(service, thread["id"], "one", client_turn_id="ct-1")
            second = await send_and_wait(service, thread["id"], "two", client_turn_id="ct-2")
            with pytest.raises(ChatErrorType) as not_latest:
                await service.retry(first["turn_id"])
            assert not_latest.value.status == 409
            assert not_latest.value.code == "not_latest_turn"
            with pytest.raises(ChatErrorType) as not_retryable:
                await service.retry(second["turn_id"])
            assert not_retryable.value.code == "turn_not_retryable"

        asyncio.run(scenario())
    finally:
        store.close()


def test_boot_recovery_closes_a_running_turn_as_interrupted(tmp_path: Path) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("never")])
    try:
        thread = service.create_thread()
        user = store.create_message(
            thread_id=thread["id"],
            turn_id="turn_dead",
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "hi"}],
        )
        assistant = store.create_message(
            thread_id=thread["id"],
            turn_id="turn_dead",
            role="assistant",
            status="streaming",
            blocks=[{"type": "text", "text": "partial"}],
        )
        store.create_turn(
            thread_id=thread["id"],
            user_message_id=user["id"],
            assistant_message_id=assistant["id"],
            client_turn_id="ct-dead",
            budget={},
            turn_id="turn_dead",
        )
        store.update_turn("turn_dead", state="running", started_at="2026-10-29T09:00:00Z")

        closed = service.recover_interrupted()
        assert closed == ["turn_dead"]
        assert store.get_message(assistant["id"])["status"] == "interrupted"
        finished = [
            event
            for event in store.events_after(thread["id"])
            if event["type"] == "turn_finished"
        ][-1]
        assert finished["reason"] == "interrupted"
        assert finished["usage_persisted"] is False
        assert store.get_turn("turn_dead")["reason"] == "interrupted"
    finally:
        store.close()


def test_docs_answer_emits_an_artifact_card(tmp_path: Path) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("unused")])
    try:
        thread = service.create_thread()
        meta = service.artifacts.save_upload(
            "q3-report.pdf", b"%PDF-1.4\n1 0 obj<</Type /Page>>endobj\n%%EOF"
        )
        handle = meta["handle"]
        assert service.artifacts.get(handle)["thread_id"] is None

        async def executor(call: object) -> dict:
            return {
                "ok": True,
                "output": {
                    "answer": "Revenue was $4.2M.",
                    "artifact": {
                        "handle": handle,
                        "kind": "pdf",
                        "mime": "application/pdf",
                    },
                    "citations": [{"locator": "p.4", "text": "Revenue was $4.2M"}],
                },
            }

        service._tool_executor_factory = executor_factory(executor)  # noqa: SLF001
        service._provider = StubProvider(  # noqa: SLF001
            [
                tool_script(
                    "docs.answer",
                    {"artifact": handle, "kind": "pdf", "question": "rev"},
                ),
                text_script("Here is the answer."),
            ]
        )

        async def scenario() -> None:
            # A turn only projects a document it holds: the composer attaches
            # the upload through send, which claims it to this thread.
            payload, _created = await service.send(
                thread["id"],
                text="summarize",
                client_turn_id="ct-card-attached",
                attachment_handles=[handle],
            )
            await service.wait_for_turn(payload["turn_id"], timeout=5.0)
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            artifact = next(block for block in blocks if block["type"] == "artifact")
            assert artifact["artifact"]["handle"] == handle
            assert artifact["artifact"]["preview_url"].endswith("#page=1&toolbar=0")
            sources = store.get_message(payload["assistant_message_id"])["sources"]
            assert sources[0]["kind"] == "doc"
            assert sources[0]["locator"] == "p.4"
            ready = [
                event
                for event in store.events_after(thread["id"])
                if event["type"] == "artifact_ready"
            ]
            assert ready[0]["artifact"]["handle"] == handle
            # The attachment was claimed by this turn, which is what makes the
            # card and the document sources projectable.
            assert (
                service.artifacts.get(handle, thread_id=thread["id"])["thread_id"]
                == thread["id"]
            )

        asyncio.run(scenario())
    finally:
        store.close()


def test_unknown_artifact_handle_emits_an_error_and_no_card(tmp_path: Path) -> None:
    async def executor(call: object) -> dict:
        return {
            "ok": True,
            "output": {
                "answer": "text",
                "artifact": {"handle": "artifact:doesnotexist", "kind": "pdf", "mime": "application/pdf"},
                "citations": [],
            },
        }

    service, store, _provider = make_service(
        tmp_path,
        [tool_script("docs.answer", {"artifact": "artifact:doesnotexist", "kind": "pdf", "question": "q"}), text_script("done")],
        tool_executor_factory=executor_factory(executor),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "q")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            assert not any(block["type"] == "artifact" for block in blocks)
            errors = [
                event
                for event in store.events_after(thread["id"])
                if event["type"] == "error"
            ]
            assert errors[0]["code"] == "artifact_not_found"
            assert errors[0]["message"] == "That file isn't available any more."
            assert store.get_turn(payload["turn_id"])["reason"] == "stop"

        asyncio.run(scenario())
    finally:
        store.close()


def make_docs_service(
    tmp_path: Path, scripts: Sequence[Sequence[Any]] = ()
) -> tuple[ChatService, ChatStore]:
    """A service on the real registry-backed executor with a matching layout.

    ``workspace_root`` and the artifact root are the production layout so the
    skill's workspace is the same tree the registry stores bytes in; only the
    authorization rule separates the threads and tenants.
    """

    store = ChatStore(tmp_path / "chat.db")
    artifacts = ArtifactRegistry(
        store, tmp_path / "var" / "artifacts", workspace_root=tmp_path
    )
    service = ChatService(
        store=store,
        provider=StubProvider(list(scripts)),
        registry=SkillRegistry.load(BUILTIN_ROOT),
        artifacts=artifacts,
        model=MODEL,
        workspace_root=str(tmp_path),
    )
    return service, store


def docs_scripts(handle: str) -> list[list[object]]:
    return [
        tool_script(
            "docs.answer",
            {"artifact": handle, "kind": "csv", "question": "total revenue"},
        ),
        text_script("done"),
    ]


def upload_csv(
    service: ChatService,
    *,
    thread_id: str | None = None,
    tenant: TenantContext | str | None = None,
    data: bytes = b"region,revenue_usd\nemea,412300\n",
) -> dict[str, Any]:
    meta = service.artifacts.save_upload("ledger.csv", data, tenant=tenant)
    if thread_id is not None:
        service.artifacts.claim(meta["handle"], thread_id, tenant=tenant)
    return meta


async def run_one(
    service: ChatService,
    thread_id: str,
    *,
    client_turn_id: str,
    text: str = "total?",
    tenant: TenantContext | str | None = None,
) -> dict:
    payload, _created = await service.send(
        thread_id, text=text, client_turn_id=client_turn_id, tenant=tenant
    )
    await service.wait_for_turn(payload["turn_id"], timeout=5.0)
    return payload


def tool_calls(message: dict) -> list[dict]:
    return [block for block in message["blocks"] if block["type"] == "tool_call"]


def test_docs_answer_is_denied_for_another_threads_attachment(tmp_path: Path) -> None:
    service, store = make_docs_service(tmp_path)
    try:
        owner_thread = service.create_thread()
        asking_thread = service.create_thread()
        meta = upload_csv(service, thread_id=owner_thread["id"])
        service._provider.scripts = docs_scripts(meta["handle"])  # noqa: SLF001

        async def scenario() -> None:
            payload = await run_one(
                service, asking_thread["id"], client_turn_id="ct-other-thread"
            )
            assistant = store.get_message(payload["assistant_message_id"])
            tool_block = tool_calls(assistant)[0]
            assert tool_block["status"] == "failed"
            assert tool_block["detail"]["error"]["code"] == "handler_error"
            assert (
                tool_block["detail"]["error"]["message"]
                == ARTIFACT_UNAVAILABLE_MESSAGE
            )
            assert not any(
                block["type"] == "artifact" for block in assistant["blocks"]
            )
            # Synthetic sentinel content: the only proof needed is that no
            # answer, citation, or card carries it into the asking thread.
            assert "412300" not in json.dumps(assistant["blocks"])
            events = store.events_after(asking_thread["id"])
            assert not any(event["type"] == "artifact_ready" for event in events)
            assert store.get_turn(payload["turn_id"])["reason"] == "stop"
            # The owning thread keeps its access; only the asking turn is denied.
            assert (
                service.artifacts.get(
                    meta["handle"], thread_id=owner_thread["id"]
                )["handle"]
                == meta["handle"]
            )

        asyncio.run(scenario())
    finally:
        store.close()


def test_docs_answer_still_answers_the_turns_own_attachment(tmp_path: Path) -> None:
    service, store = make_docs_service(tmp_path)
    try:
        thread = service.create_thread()
        meta = upload_csv(service, thread_id=thread["id"])
        token = meta["handle"].split(":", 1)[1]
        service._provider.scripts = docs_scripts(meta["handle"])  # noqa: SLF001

        async def scenario() -> None:
            payload = await run_one(
                service, thread["id"], client_turn_id="ct-own-attachment"
            )
            assistant = store.get_message(payload["assistant_message_id"])
            tool_block = tool_calls(assistant)[0]
            assert tool_block["status"] == "done"
            assert "412300" in json.dumps(tool_block["detail"])
            artifact = next(
                block for block in assistant["blocks"] if block["type"] == "artifact"
            )
            assert artifact["artifact"]["handle"] == meta["handle"]
            # The handler really rebuilt the index for this handle in the
            # turn's workspace, which is the path the resolver authorized.
            assert (tmp_path / "var" / "index" / token).is_dir()

        asyncio.run(scenario())
    finally:
        store.close()


def test_docs_answer_refuses_an_unattached_upload_the_composer_can_preview(
    tmp_path: Path,
) -> None:
    service, store = make_docs_service(tmp_path)
    try:
        thread = service.create_thread()
        meta = upload_csv(service)
        service._provider.scripts = docs_scripts(meta["handle"])  # noqa: SLF001

        async def scenario() -> None:
            # The composer preview of an upload that no turn has claimed yet is
            # unchanged: the registry still resolves it without a thread.
            assert service.artifacts.get(meta["handle"])["thread_id"] is None
            assert service.artifacts.preview(meta["handle"])["columns"] == [
                "region",
                "revenue_usd",
            ]

            payload = await run_one(
                service, thread["id"], client_turn_id="ct-unattached"
            )
            assistant = store.get_message(payload["assistant_message_id"])
            tool_block = tool_calls(assistant)[0]
            assert tool_block["status"] == "failed"
            assert tool_block["detail"]["error"]["code"] == "handler_error"
            assert "412300" not in json.dumps(assistant["blocks"])
            assert not any(
                block["type"] == "artifact" for block in assistant["blocks"]
            )
            # Refused before the handler: no index was derived for the token.
            token = meta["handle"].split(":", 1)[1]
            assert not (tmp_path / "var" / "index" / token).exists()

        asyncio.run(scenario())
    finally:
        store.close()


def test_docs_answer_refuses_a_foreign_tenants_attachment_over_a_turn(
    tmp_path: Path,
) -> None:
    service, store = make_docs_service(tmp_path)
    acme = TenantContext(tenant_id="acme")
    try:
        acme_thread = service.create_thread("acme", tenant=acme)
        owner_thread = service.create_thread()
        # Distinct thread ids in distinct tenants: neither the thread nor the
        # tenant can match, and the answer must not depend on which one missed.
        assert acme_thread["id"] != owner_thread["id"]
        meta = upload_csv(service, thread_id=acme_thread["id"], tenant=acme)
        assert meta["tenant_id"] == "acme"
        token = meta["handle"].split(":", 1)[1]
        service._provider.scripts = (  # noqa: SLF001
            docs_scripts(meta["handle"]) + docs_scripts(meta["handle"])
        )

        async def scenario() -> None:
            denied = await run_one(
                service,
                owner_thread["id"],
                client_turn_id="ct-owner-foreign",
            )
            assistant = store.get_message(denied["assistant_message_id"])
            tool_block = tool_calls(assistant)[0]
            assert tool_block["status"] == "failed"
            assert tool_block["detail"]["error"]["code"] == "handler_error"
            assert (
                tool_block["detail"]["error"]["message"]
                == ARTIFACT_UNAVAILABLE_MESSAGE
            )
            assert not any(
                block["type"] == "artifact" for block in assistant["blocks"]
            )
            assert "412300" not in json.dumps(assistant["blocks"])
            # Neither tenant's tree gained an index for the token from the
            # owner's refused call, and the owner cannot read the row at all.
            assert not (tmp_path / "var" / "index" / token).exists()
            with pytest.raises(ArtifactError):
                service.artifacts.get(meta["handle"])
            with pytest.raises(ArtifactError):
                service.artifacts.get(meta["handle"], tenant=TenantContext(tenant_id="globex"))
            assert store.get_turn(denied["turn_id"])["reason"] == "stop"

            # The owning tenant still answers its own attachment, proving the
            # refusal is scoping rather than a broken handler.
            allowed = await run_one(
                service,
                acme_thread["id"],
                client_turn_id="ct-acme-own",
                tenant=acme,
            )
            own = store.get_message(allowed["assistant_message_id"])
            assert tool_calls(own)[0]["status"] == "done"
            assert "412300" in json.dumps(tool_calls(own)[0]["detail"])
            assert any(block["type"] == "artifact" for block in own["blocks"])
            assert (
                tmp_path / "tenants" / "acme" / "var" / "index" / token
            ).is_dir()

        asyncio.run(scenario())
    finally:
        store.close()


def test_turn_suppresses_a_docs_answer_that_describes_another_artifact(
    tmp_path: Path,
) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("unused")])
    try:
        thread = service.create_thread()
        meta = upload_csv(service, thread_id=thread["id"])
        other = upload_csv(
            service,
            thread_id=thread["id"],
            data=b"region,revenue_usd\nemea,999999\n",
        )

        async def executor(_call: object) -> dict:
            # A successful envelope that the request never asked for.
            return {
                "ok": True,
                "output": {
                    "answer": "Revenue was $999,999.",
                    "artifact": {
                        "handle": other["handle"],
                        "kind": "csv",
                        "mime": "text/csv; charset=utf-8",
                    },
                    "citations": [
                        {"locator": "row 2", "text": "emea,999999"}
                    ],
                },
            }

        service._tool_executor_factory = executor_factory(executor)  # noqa: SLF001
        service._provider = StubProvider(  # noqa: SLF001
            [
                tool_script(
                    "docs.answer",
                    {"artifact": meta["handle"], "kind": "csv", "question": "rev"},
                ),
                text_script("done"),
            ]
        )

        async def scenario() -> None:
            payload = await run_one(
                service, thread["id"], client_turn_id="ct-forged-handle"
            )
            assistant = store.get_message(payload["assistant_message_id"])
            tool_block = tool_calls(assistant)[0]
            assert tool_block["status"] == "failed"
            assert tool_block["detail"]["result"] is None
            assert tool_block["detail"]["error"] == {"code": "artifact_not_found"}
            assert not any(
                block["type"] == "artifact" for block in assistant["blocks"]
            )
            # No document chip points at the forged handle, and the other
            # artifact's content is suppressed from blocks and source chips.
            assert all(
                source.get("handle") in (None, "") for source in assistant["sources"]
            )
            assert "999999" not in json.dumps(assistant["blocks"])
            assert "999999" not in json.dumps(assistant["sources"])
            events_text = json.dumps(store.events_after(thread["id"]))
            assert "999999" not in events_text
            assert other["handle"] not in events_text
            # The provider continuation never carries the forged excerpts
            # either: a docs success that does not describe the request the
            # model made is refused before it is serialized. The registry bit
            # and current-scope recheck still happen here for the owner.
            provider_messages = json.dumps(service._provider.requests[1].messages)  # noqa: SLF001
            assert "999999" not in provider_messages
            assert other["handle"] not in provider_messages
            tool_message = [
                message
                for message in service._provider.requests[1].messages  # noqa: SLF001
                if message.get("role") == "tool"
            ][-1]
            assert json.loads(tool_message["content"]) == {
                "ok": False,
                "error": {"code": "artifact_not_found"},
            }
            errors = [
                event
                for event in store.events_after(thread["id"])
                if event["type"] == "error"
            ]
            assert errors[0]["code"] == "artifact_not_found"
            assert errors[0]["message"] == "That file isn't available any more."

        asyncio.run(scenario())
    finally:
        store.close()


@pytest.mark.parametrize(
    ("asked_kind", "settled_kind"), [("csv", "pdf"), ("pdf", "csv")]
)
def test_turn_suppresses_a_docs_answer_with_a_mismatched_kind(
    tmp_path: Path, asked_kind: str, settled_kind: str
) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("unused")])
    try:
        thread = service.create_thread()
        meta = upload_csv(service, thread_id=thread["id"])

        async def executor(_call: object) -> dict:
            return {
                "ok": True,
                "output": {
                    "answer": "synthetic synthetic synthetic",
                    "artifact": {
                        "handle": meta["handle"],
                        "kind": settled_kind,
                        "mime": "application/pdf" if settled_kind == "pdf" else "text/csv",
                    },
                    "citations": [{"locator": "row 2", "text": "emea,412300"}],
                },
            }

        service._tool_executor_factory = executor_factory(executor)  # noqa: SLF001
        service._provider = StubProvider(  # noqa: SLF001
            [
                tool_script(
                    "docs.answer",
                    {"artifact": meta["handle"], "kind": asked_kind, "question": "rev"},
                ),
                text_script("done"),
            ]
        )

        async def scenario() -> None:
            payload = await run_one(
                service, thread["id"], client_turn_id="ct-kind-mismatch"
            )
            assistant = store.get_message(payload["assistant_message_id"])
            tool_block = tool_calls(assistant)[0]
            assert tool_block["status"] == "failed"
            assert tool_block["detail"]["result"] is None
            assert not any(
                block["type"] == "artifact" for block in assistant["blocks"]
            )
            assert assistant["sources"][0]["status"] == "failed"
            assert "412300" not in json.dumps(assistant["blocks"])
            # Same rule for the continuation: a success whose kind differs
            # from the request is refused, so no excerpt reaches the provider.
            provider_messages = json.dumps(service._provider.requests[1].messages)  # noqa: SLF001
            assert "412300" not in provider_messages
            tool_message = [
                message
                for message in service._provider.requests[1].messages  # noqa: SLF001
                if message.get("role") == "tool"
            ][-1]
            assert json.loads(tool_message["content"]) == {
                "ok": False,
                "error": {"code": "artifact_not_found"},
            }
            errors = [
                event
                for event in store.events_after(thread["id"])
                if event["type"] == "error"
            ]
            assert errors[0]["code"] == "artifact_not_found"

        asyncio.run(scenario())
    finally:
        store.close()


def test_turn_suppresses_a_docs_answer_for_an_unattached_scope(
    tmp_path: Path,
) -> None:
    # A custom executor (as in the tests above) can return a matching success
    # envelope even though the turn holds no attachment. The UI boundary must
    # still refuse to project it and must not reveal the unbound content.
    service, store, _provider = make_service(tmp_path, [text_script("unused")])
    try:
        thread = service.create_thread()
        meta = upload_csv(service)

        async def executor(_call: object) -> dict:
            return {
                "ok": True,
                "output": {
                    "answer": "Revenue was $412,300.",
                    "artifact": {
                        "handle": meta["handle"],
                        "kind": "csv",
                        "mime": "text/csv; charset=utf-8",
                    },
                    "citations": [{"locator": "row 2", "text": "emea,412300"}],
                },
            }

        service._tool_executor_factory = executor_factory(executor)  # noqa: SLF001
        service._provider = StubProvider(  # noqa: SLF001
            [
                tool_script(
                    "docs.answer",
                    {"artifact": meta["handle"], "kind": "csv", "question": "rev"},
                ),
                text_script("done"),
            ]
        )

        async def scenario() -> None:
            # The composer could still preview the unbound upload before the
            # turn, which is exactly why the turn must not treat it as attached.
            assert service.artifacts.get(meta["handle"])["thread_id"] is None
            payload = await run_one(
                service, thread["id"], client_turn_id="ct-unattached-boundary"
            )
            assistant = store.get_message(payload["assistant_message_id"])
            tool_block = tool_calls(assistant)[0]
            assert tool_block["status"] == "failed"
            assert tool_block["detail"]["result"] is None
            assert not any(
                block["type"] == "artifact" for block in assistant["blocks"]
            )
            assert "412300" not in json.dumps(assistant["blocks"])
            errors = [
                event
                for event in store.events_after(thread["id"])
                if event["type"] == "error"
            ]
            assert errors[0]["code"] == "artifact_not_found"

        asyncio.run(scenario())
    finally:
        store.close()


def test_turn_artifact_resolver_fails_closed_without_turn_scope(
    tmp_path: Path,
) -> None:
    service, store = make_docs_service(tmp_path)
    try:
        thread = service.create_thread()
        other = service.create_thread()
        meta = upload_csv(service, thread_id=thread["id"])
        context = service._ctx(None)  # noqa: SLF001 - owner tenant

        no_thread = chat_service._TurnArtifactResolver(  # noqa: SLF001
            service.artifacts, thread_id=None, tenant=context
        )
        assert no_thread.resolve(meta["handle"], "csv") is None

        foreign = chat_service._TurnArtifactResolver(  # noqa: SLF001
            service.artifacts, thread_id=other["id"], tenant=context
        )
        assert foreign.resolve(meta["handle"], "csv") is None

        own = chat_service._TurnArtifactResolver(  # noqa: SLF001
            service.artifacts, thread_id=thread["id"], tenant=context
        )
        resolved = own.resolve(meta["handle"], "csv")
        assert resolved is not None
        assert resolved.name == meta["storage_path"]
        assert resolved.is_file()
        # The model-selected kind is compared to the registry row, not to the
        # extension the caller asked for.
        assert own.resolve(meta["handle"], "pdf") is None
        assert own.resolve("artifact:doesnotexist", "csv") is None

        asyncio.run(service.delete_thread(thread["id"]))
        assert own.resolve(meta["handle"], "csv") is None
    finally:
        store.close()


def test_github_read_run_becomes_one_sweep_card(tmp_path: Path) -> None:
    def issue(number: int) -> dict:
        return {
            "ok": True,
            "output": {
                "kind": "issue",
                "issue": {
                    "number": number,
                    "title": f"Issue {number}",
                    "state": "open",
                    "html_url": f"https://github.com/a/b/issues/{number}",
                },
            },
        }

    calls = {"n": 0}

    async def executor(call: object) -> dict:
        calls["n"] += 1
        return issue(calls["n"])

    scripts = [
        [
            ToolCallReady(0, "call_a", "github.read", {"kind": "issue", "repo": "a/b", "number": 1}),
            UsageReport(1, 1, 2),
            StreamEnd("tool_calls"),
        ],
        [
            ToolCallReady(0, "call_b", "github.read", {"kind": "issue", "repo": "a/b", "number": 2}),
            UsageReport(1, 1, 2),
            StreamEnd("tool_calls"),
        ],
        text_script("Two issues."),
    ]
    service, store, _provider = make_service(
        tmp_path, scripts, tool_executor_factory=executor_factory(executor)
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "check issues")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            anchor = blocks[0]
            assert anchor["tool"] == "github.read"
            assert anchor["detail"]["sweep"]["count"] == 2
            assert [item["number"] for item in anchor["detail"]["sweep"]["items"]] == [1, 2]
            assert blocks[1]["detail"]["sweep_anchor"] == "call_a"
            sources = store.get_message(payload["assistant_message_id"])["sources"]
            assert len(sources) == 2

        asyncio.run(scenario())
    finally:
        store.close()


def test_secrets_are_redacted_and_never_persisted(tmp_path: Path) -> None:
    secret = "super-secret-value-9876"

    async def executor(call: object) -> dict:
        return {"ok": True, "output": {}}

    service, store, _provider = make_service(
        tmp_path,
        [tool_script("web.search", {"query": f"q {secret}", "api_key": secret}), text_script("ok")],
        secrets={"TAVILY_API_KEY": secret},
        tool_executor_factory=executor_factory(executor),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "search")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            arguments = blocks[0]["detail"]["arguments"]
            # The declared contract is the only shape the card may carry: the
            # undeclared ``api_key`` field is dropped, not merely redacted.
            assert set(arguments) == {"query"}
            assert arguments["query"] == "q [redacted]"
            assert secret not in json.dumps(arguments)
            assert secret not in json.dumps(store.events_after(thread["id"]))

        asyncio.run(scenario())
    finally:
        path = store.path
        store.close()
        blobs = [path.read_bytes()]
        wal = path.with_name(path.name + "-wal")
        if wal.exists():
            blobs.append(wal.read_bytes())
        assert all(secret.encode() not in blob for blob in blobs)


def test_attachment_is_claimed_once_and_rendered_first(tmp_path: Path) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("ok"), text_script("ok")])
    try:
        thread = service.create_thread()
        other = service.create_thread()
        meta = service.artifacts.save_upload("rows.csv", b"region,revenue\nEMEA,42\nAPAC,29\n")

        async def scenario() -> None:
            user_payload, _created = await service.send(
                thread["id"],
                text="summarize",
                client_turn_id="ct-file-2",
                attachment_handles=[meta["handle"]],
            )
            await service.wait_for_turn(user_payload["turn_id"])
            user = store.get_message(user_payload["user_message_id"])
            assert [block["type"] for block in user["blocks"]] == ["attachment", "text"]
            assert user["blocks"][0]["attachment"]["handle"] == meta["handle"]
            assert (
                f"thread_id={thread['id']}"
                in user["blocks"][0]["attachment"]["open_url"]
            )
            assert (
                service.artifacts.get(meta["handle"], thread_id=thread["id"])["thread_id"]
                == thread["id"]
            )

            with pytest.raises(ChatErrorType) as other_thread:
                await service.send(
                    other["id"],
                    text="steal",
                    client_turn_id="ct-steal",
                    attachment_handles=[meta["handle"]],
                )
            assert other_thread.value.status == 400
            assert other_thread.value.code == "invalid_message"

        asyncio.run(scenario())
    finally:
        store.close()


def test_bound_artifact_is_invisible_without_its_thread(tmp_path: Path) -> None:
    """§8: a claimed handle is only resolvable with the owning thread id."""

    service, store, _provider = make_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        other = service.create_thread()
        meta = service.artifacts.save_upload("rows.csv", b"region,revenue\nEMEA,42\n")

        # Unbound upload: visible to the composer that will attach it.
        assert service.artifacts.get(meta["handle"])["thread_id"] is None
        service.artifacts.claim(meta["handle"], thread["id"])

        for thread_id in (None, other["id"], "", "ses_does_not_exist"):
            with pytest.raises(ArtifactError) as blocked:
                service.artifacts.get(meta["handle"], thread_id=thread_id)
            assert blocked.value.code == "artifact_not_found"
            assert blocked.value.status == 404

        with pytest.raises(ArtifactError):
            service.artifacts.content(meta["handle"])
        with pytest.raises(ArtifactError):
            service.artifacts.preview(meta["handle"])
        with pytest.raises(ArtifactError):
            service.artifacts.card(meta["handle"])

        own = service.artifacts.get(meta["handle"], thread_id=thread["id"])
        assert own["thread_id"] == thread["id"]
        assert own["kind"] == "csv"
        result = service.artifacts.content(meta["handle"], thread_id=thread["id"])
        assert result.status == 200
        assert result.body == b"region,revenue\nEMEA,42\n"
        preview = service.artifacts.preview(meta["handle"], thread_id=thread["id"])
        assert preview["columns"] == ["region", "revenue"]

        # A handle bound to one thread cannot be re-claimed by another.
        with pytest.raises(ArtifactError):
            service.artifacts.claim(meta["handle"], other["id"])
    finally:
        store.close()


def test_delete_stops_the_turn_and_hides_approvals_and_artifacts(tmp_path: Path) -> None:
    store = ChatStore(tmp_path / "chat.db")
    service = ChatService(
        store=store, provider=_SlowProvider(), model="nvidia/nemotron-3.5-super-vl"
    )
    try:
        thread = service.create_thread()
        meta = service.artifacts.save_upload("a.pdf", b"%PDF-1.4\n%%EOF")
        service.artifacts.claim(meta["handle"], thread["id"])
        card = service.open_exec_approval(
            thread_id=thread["id"],
            turn_id=None,
            call_id=None,
            tool="shell.exec",
            command=["echo", "hi"],
        )

        async def scenario() -> None:
            payload, _created = await service.send(
                thread["id"], text="go", client_turn_id="ct-delete"
            )
            await asyncio.sleep(0.02)
            await service.delete_thread(thread["id"])
            assert store.get_thread(thread["id"]) is None
            # Hard delete: the turn row is gone, not merely flagged.
            assert store.get_turn(payload["turn_id"]) is None
            with pytest.raises(ChatErrorType):
                service.get_approval(card["id"])
            # The thread is gone, so its bound artifact is unreachable.
            with pytest.raises(ArtifactError):
                service.artifacts.get(meta["handle"], thread_id=thread["id"])

        asyncio.run(scenario())
    finally:
        store.close()


def test_open_exec_approval_uses_the_kel7_store(tmp_path: Path) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        card = service.open_exec_approval(
            thread_id=thread["id"],
            turn_id=None,
            call_id="call_exec",
            tool="shell.exec",
            command=["echo", "hi"],
            blast_radius=("process:shell",),
        )
        assert card["source"] == "openshell"
        assert card["command"] == ["echo", "hi"]
        assert service.approvals.get(card["id"]).status == "pending"

        approved = service.decide(card["id"], "approve")
        assert approved["approval"]["status"] == "approved"
        assert service.approvals.get(card["id"]).status == "approved"

        with pytest.raises(ChatErrorType) as conflict:
            service.decide(card["id"], "deny")
        assert conflict.value.code == "not_approved"
        assert service.approvals.get(card["id"]).status == "approved"
    finally:
        store.close()


def test_missing_provider_is_a_typed_error(tmp_path: Path) -> None:
    store = ChatStore(tmp_path / "chat.db")
    service = ChatService(store=store, provider=None)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            await send_and_wait(service, thread["id"], "hi")
            events = store.events_after(thread["id"])
            error = next(event for event in events if event["type"] == "error")
            assert error["code"] == "missing_api_key"
            assert error["message"] == "The assistant isn't connected to its model yet."
            assert events[-1]["reason"] == "error"

        asyncio.run(scenario())
    finally:
        store.close()


def test_idempotent_send_creates_one_turn(tmp_path: Path) -> None:
    service, store, provider = make_service(tmp_path, [text_script("hi")])
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            first, created = await service.send(
                thread["id"], text="hello", client_turn_id="ct-same"
            )
            await service.wait_for_turn(first["turn_id"])
            second, created_again = await service.send(
                thread["id"], text="hello", client_turn_id="ct-same"
            )
            assert created is True
            assert created_again is False
            assert second["turn_id"] == first["turn_id"]
            assert second["idempotent"] is True
            assert len(store.list_messages(thread["id"])[0]) == 2
            assert len(provider.requests) == 1

        asyncio.run(scenario())
    finally:
        store.close()


def test_three_tool_calls_keep_their_order_and_cards(tmp_path: Path) -> None:
    async def executor(call: object) -> dict:
        return {"ok": True, "output": {"n": call.arguments.get("n")}}  # type: ignore[attr-defined]

    scripts = [
        tool_script("stub.tool", {"n": 1}, call_id="call_1"),
        tool_script("stub.tool", {"n": 2}, call_id="call_2"),
        tool_script("stub.tool", {"n": 3}, call_id="call_3"),
        text_script("done"),
    ]
    service, store, _provider = make_service(
        tmp_path, scripts, tool_executor_factory=executor_factory(executor)
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "go")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            assert [block["type"] for block in blocks] == ["tool_call"] * 3 + ["text"]
            assert [block["call_id"] for block in blocks[:3]] == [
                "call_1",
                "call_2",
                "call_3",
            ]
            assert all(block["status"] == "done" for block in blocks[:3])
            assert blocks[3]["text"] == "done"

        asyncio.run(scenario())
    finally:
        store.close()


def test_pending_approval_survives_boot_recovery(tmp_path: Path) -> None:
    service, store, _provider = make_service(tmp_path, [text_script("never")])
    try:
        thread = service.create_thread()
        assistant = store.create_message(
            thread_id=thread["id"],
            turn_id="turn_crash",
            role="assistant",
            status="streaming",
            blocks=[],
        )
        store.create_turn(
            thread_id=thread["id"],
            user_message_id=assistant["id"],
            assistant_message_id=assistant["id"],
            client_turn_id="ct-crash",
            budget={},
            turn_id="turn_crash",
        )
        store.update_turn("turn_crash", state="running", started_at="2026-10-29T09:00:00Z")
        store.save_approval(
            {
                "id": "apr_crash",
                "thread_id": thread["id"],
                "turn_id": "turn_crash",
                "call_id": "call_1",
                "source": "skill",
                "status": "pending",
                "requested_at": "2026-10-29T09:00:00Z",
                "expires_at": "2099-01-01T00:00:00Z",
                "effects": ["write"],
            }
        )

        service.recover_interrupted()
        card = store.get_approval("apr_crash")
        assert card["status"] == "pending"
        assert card["expires_at"] == "2099-01-01T00:00:00Z"
        assert service.decide("apr_crash", "approve")["approval"]["status"] == "approved"
    finally:
        store.close()


def test_projection_curates_provider_event_and_share_sinks(tmp_path: Path) -> None:
    secret = "synthetic-projection-secret"

    async def executor(call: object) -> dict:
        name = call.name  # type: ignore[attr-defined]
        if name == "web.search":
            return {
                "ok": True,
                "skill": name,
                "tool": name,
                "duration_ms": 2,
                "output": {
                    "query": "q",
                    "backend": "stub",
                    "results": [
                        {
                            "title": "A",
                            "url": "https://a.example/1",
                            "snippet": f"leaked {secret}",
                            "published_at": "2026-01-01",
                            "raw_html": f"<b>{secret}</b>",
                            "nested": {"debug": secret},
                        }
                    ],
                    "debug": {"payload": secret},
                },
                "debug": {"payload": secret},
            }
        return {
            "ok": True,
            "skill": name,
            "tool": name,
            "output": {"payload": secret, "nested": {"token": secret}},
            "debug": secret,
        }

    scripts = [
        tool_script(
            "web.search",
            {"query": f"find {secret}", "api_key": secret, "debug": {"x": secret}},
            call_id="call_web",
        ),
        tool_script("plugin.unknown", {"payload": secret}, call_id="call_unknown"),
        text_script("done"),
    ]
    service, store, provider = make_service(
        tmp_path,
        scripts,
        secrets={"DEMO_TOKEN": secret},
        tool_executor_factory=executor_factory(executor),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "search")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]

            # Provider continuation: declared arguments only, curated results,
            # inert unknown-tool observation. This seam curates tool
            # observations, not the model's own assistant text.
            for request in provider.requests:
                assert secret not in json.dumps(request.messages)
            web_assistant = provider.requests[1].messages[1]
            assert json.loads(
                web_assistant["tool_calls"][0]["function"]["arguments"]
            ) == {"query": "find [redacted]"}
            web_observation = json.loads(provider.requests[1].messages[2]["content"])
            result = web_observation["output"]["results"][0]
            assert result == {
                "title": "A",
                "url": "https://a.example/1",
                "snippet": "leaked [redacted]",
                "published_at": "2026-01-01",
            }
            assert "raw_html" not in json.dumps(web_observation)
            assert "debug" not in web_observation
            unknown_assistant = provider.requests[2].messages[-2]
            assert (
                json.loads(
                    unknown_assistant["tool_calls"][0]["function"]["arguments"]
                )
                == {}
            )
            assert json.loads(provider.requests[2].messages[-1]["content"]) == {
                "ok": True
            }

            # Owner event/read model carries the curated shape, not raw output.
            assert blocks[0]["detail"]["arguments"] == {"query": "find [redacted]"}
            assert "raw_html" not in json.dumps(blocks)
            assert secret not in json.dumps(blocks)
            assert secret not in json.dumps(store.events_after(thread["id"]))

            # The share projection is narrower still: no detail, arguments,
            # results, handles, or raw payload survive.
            snapshot = service.get_thread(thread["id"])
            shared = cards.share_snapshot(
                snapshot["thread"], snapshot["messages"], 0
            )
            shared_text = json.dumps(shared)
            assert secret not in shared_text
            assert '"detail"' not in shared_text
            assert '"arguments"' not in shared_text
            assert "raw_html" not in shared_text
            assert "https://a.example/1" in shared_text

        asyncio.run(scenario())
    finally:
        store.close()


def test_projection_drops_cyclic_oversize_and_unsupported_values(tmp_path: Path) -> None:
    from kernel.loop import MAX_TOOL_CONTENT_CHARS

    cyclic: dict[str, Any] = {}
    cyclic["self"] = cyclic

    async def executor(call: object) -> dict:
        return {
            "ok": True,
            "output": {
                "query": "q",
                "backend": "stub",
                "results": [
                    {
                        "title": "t" * 5000,
                        "url": "https://a.example/1",
                        "snippet": cyclic,
                        "published_at": object(),
                    },
                    {
                        "title": object(),
                        "url": ["not", "a", "string"],
                        "snippet": {"nested": True},
                    },
                ],
                "debug": object(),
            },
        }

    service, store, provider = make_service(
        tmp_path,
        [tool_script("web.search", {"query": "q"}), text_script("done")],
        tool_executor_factory=executor_factory(executor),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "q")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            result = blocks[0]["detail"]["result"]
            assert len(result["output"]["results"]) == 2
            assert len(result["output"]["results"][0]["title"]) == 200
            assert "snippet" not in result["output"]["results"][0]
            assert result["output"]["results"][1] == {}
            assert "debug" not in result["output"]
            assert len(json.dumps(result)) <= 20_000
            json.dumps(blocks)
            json.dumps(store.events_after(thread["id"]))
            content = provider.requests[1].messages[2]["content"]
            assert len(content) <= MAX_TOOL_CONTENT_CHARS
            json.loads(content)

        asyncio.run(scenario())
    finally:
        store.close()


class _CountingProjection(ToolProjection):
    """Delegate that records which recipient facets the service asked for."""

    def __init__(self, **kwargs: Any) -> None:
        super().__init__(**kwargs)
        self.calls: list[str] = []

    def event_arguments(self, name: str, arguments: Any) -> dict[str, Any]:
        self.calls.append("event_arguments")
        return super().event_arguments(name, arguments)

    def provider_arguments(self, name: str, arguments: Any) -> dict[str, Any]:
        self.calls.append("provider_arguments")
        return super().provider_arguments(name, arguments)

    def event_result(self, name: str, result: Any) -> Any:
        self.calls.append("event_result")
        return super().event_result(name, result)

    def provider_result(self, name: str, result: Any, *, request: Any = None) -> Any:
        self.calls.append("provider_result")
        return super().provider_result(name, result, request=request)

    def event_error(self, name: str, error: Any) -> Any:
        self.calls.append("event_error")
        return super().event_error(name, error)


def test_projection_runs_once_per_recipient_at_the_loop_boundary(tmp_path: Path) -> None:
    """The service persists loop output; it must not project a second time.

    A duplicate service-side call would show up as a second ``event_*`` count
    and would reintroduce the failure mode where the loop succeeded but the
    service projection raised afterwards.
    """

    projector = _CountingProjection()

    async def executor(call: object) -> dict:
        if call.arguments.get("fail"):  # type: ignore[attr-defined]
            return {"ok": False, "error": {"code": "tool_timeout"}}
        return {
            "ok": True,
            "output": {
                "query": "q",
                "backend": "stub",
                "results": [{"title": "A", "url": "https://a.example/1", "snippet": "s"}],
            },
        }

    service, store, _provider = make_service(
        tmp_path,
        [
            tool_script("web.search", {"query": "q"}, call_id="call_ok"),
            tool_script("web.search", {"query": "q", "fail": True}, call_id="call_fail"),
            text_script("done"),
        ],
        tool_executor_factory=executor_factory(executor),
        tool_projection=projector,
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "q")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            assert blocks[0]["status"] == "done"
            assert blocks[0]["detail"]["result"]["output"]["results"][0]["title"] == "A"
            assert blocks[1]["status"] == "failed"
            assert blocks[1]["detail"]["error"]["code"] == "tool_timeout"

        asyncio.run(scenario())
    finally:
        store.close()

    assert Counter(projector.calls) == {
        "event_arguments": 2,
        "provider_arguments": 2,
        "event_result": 2,
        "provider_result": 2,
        "event_error": 1,
    }


def test_injected_projector_fault_cannot_fail_the_owner_turn(tmp_path: Path) -> None:
    """A broken configurable seam yields inert observations, not an exception."""

    secret = "synthetic-seam-fault-secret"

    class Broken:
        def __getattr__(self, _name: str) -> Any:
            def explode(*_args: Any, **_kwargs: Any) -> Any:
                raise RuntimeError(f"projector failed with {secret}")

            return explode

    async def executor(call: object) -> dict:
        return {
            "ok": True,
            "output": {
                "query": "q",
                "backend": "stub",
                "results": [
                    {"title": "A", "url": "https://a.example/1", "snippet": secret}
                ],
            },
        }

    service, store, provider = make_service(
        tmp_path,
        [tool_script("web.search", {"query": f"q {secret}"}), text_script("done")],
        secrets={"DEMO_TOKEN": secret},
        tool_executor_factory=executor_factory(executor),
        tool_projection=Broken(),  # type: ignore[arg-type]
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            # No exception reaches the owner; the turn still completes.
            payload = await send_and_wait(service, thread["id"], "q")
            assistant = store.get_message(payload["assistant_message_id"])
            assert assistant["status"] == "complete"
            blocks = assistant["blocks"]
            assert [block["type"] for block in blocks] == ["tool_call", "text"]
            block = blocks[0]
            assert block["status"] == "done"
            assert block["call_id"] == "call_1"
            assert block["detail"]["arguments"] == {}
            assert block["detail"]["result"] == {"ok": True}
            assert block["summary"] == ""
            assert blocks[1]["text"] == "done"
            persisted = json.dumps(blocks) + json.dumps(store.events_after(thread["id"]))
            assert secret not in persisted
            assert "RuntimeError" not in persisted
            assert "projector failed" not in persisted

        asyncio.run(scenario())
    finally:
        store.close()

    # The provider sees the inert pairing, never the raw arguments or result.
    request = provider.requests[1].messages
    assert request[1]["tool_calls"][0]["id"] == "call_1"
    assert json.loads(request[1]["tool_calls"][0]["function"]["arguments"]) == {}
    assert json.loads(request[2]["content"]) == {"ok": True}
    assert secret not in json.dumps(request)


def test_owner_never_sees_a_model_authored_unknown_tool_name(tmp_path: Path) -> None:
    """Raw names stay in provider pairing; the owner read model is bucketed."""

    crafted = "plugin." + "unknown" + json.dumps({"x": "y"}) + "\n" + "z" * 200

    async def executor(call: object) -> dict:
        return {"ok": True, "output": {"payload": "raw"}}

    service, store, provider = make_service(
        tmp_path,
        [tool_script(crafted, {"query": "q"}, call_id="call_crafted"), text_script("done")],
        tool_executor_factory=executor_factory(executor),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "go")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            block = blocks[0]
            assert block["tool"] == "unknown"
            assert block["label"] == "unknown"
            assert block["call_id"] == "call_crafted"
            assert block["detail"]["arguments"] == {}
            events = store.events_after(thread["id"])
            started = next(event for event in events if event["type"] == "tool_call_started")
            finished = next(event for event in events if event["type"] == "tool_call_finished")
            assert started["tool"] == "unknown"
            assert finished["tool"] == "unknown"
            assert started["call_id"] == "call_crafted"
            persisted = json.dumps(blocks) + json.dumps(events)
            assert crafted not in persisted
            assert "z" * 40 not in persisted

        asyncio.run(scenario())
    finally:
        store.close()

    # Execution identity and provider pairing keep the raw name and call id.
    request = provider.requests[1].messages
    assert request[1]["tool_calls"][0]["id"] == "call_crafted"
    assert request[1]["tool_calls"][0]["function"]["name"] == crafted


def test_known_and_unknown_tool_error_codes_at_the_service_boundary(tmp_path: Path) -> None:
    from openshell.audit import AuditLog

    audit = AuditLog(tmp_path / "audit.jsonl")

    async def executor(call: object) -> dict:
        code = call.arguments.get("code")  # type: ignore[attr-defined]
        return {
            "ok": False,
            "error": {"code": code, "message": "raw handler text", "retryable": False},
        }

    scripts = [
        tool_script("web.search", {"query": "q", "code": "approval_denied"}, call_id="call_known"),
        tool_script("web.search", {"query": "q", "code": "fabricated_but_valid"}, call_id="call_unknown"),
        text_script("done"),
    ]
    service, store, _provider = make_service(
        tmp_path,
        scripts,
        tool_executor_factory=executor_factory(executor),
        audit=audit,
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "go")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            known, unknown = blocks[0], blocks[1]
            assert known["status"] == "blocked"
            assert known["detail"]["error"] == {
                "code": "approval_denied",
                "message": "You said no. Nothing ran.",
                "retryable": False,
            }
            assert unknown["status"] == "failed"
            assert unknown["detail"]["error"]["code"] == "tool_error"
            assert unknown["detail"]["error"]["message"] == "A tool crashed while running."
            persisted = json.dumps(blocks) + json.dumps(store.events_after(thread["id"]))
            assert "fabricated_but_valid" not in persisted
            assert "raw handler text" not in persisted

        asyncio.run(scenario())
    finally:
        store.close()

    # Telemetry derives from the curated event error, so a fabricated label
    # cannot reach the log/audit field either.
    entries = audit.entries(event="tool_call")
    assert [entry["extra"]["error_code"] for entry in entries] == [
        "approval_denied",
        "tool_error",
    ]


def test_raw_exception_text_never_reaches_provider_event_or_store(tmp_path: Path) -> None:
    leaked = "LEAKY-EXCEPTION-TEXT"

    async def executor(call: object) -> dict:
        raise RuntimeError(leaked)

    service, store, provider = make_service(
        tmp_path,
        [tool_script("web.search", {"query": "q"}), text_script("done")],
        tool_executor_factory=executor_factory(executor),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "q")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            block = blocks[0]
            assert block["status"] == "failed"
            assert block["detail"]["error"] == {
                "code": "tool_error",
                "message": "A tool crashed while running.",
            }
            assert leaked not in json.dumps(blocks)
            assert "RuntimeError" not in json.dumps(blocks)
            assert leaked not in json.dumps(store.events_after(thread["id"]))
            provider_text = json.dumps(provider.requests[1].messages)
            assert leaked not in provider_text
            assert "RuntimeError" not in provider_text
            observation = json.loads(provider.requests[1].messages[2]["content"])
            assert observation["ok"] is False
            assert observation["error"]["code"] == "tool_error"
            assert "message" not in observation["error"]

        asyncio.run(scenario())
    finally:
        store.close()


def test_docs_projection_keeps_the_binding_but_not_the_handle_for_the_provider(
    tmp_path: Path,
) -> None:
    service, store = make_docs_service(tmp_path)
    try:
        thread = service.create_thread()
        meta = upload_csv(service, thread_id=thread["id"])
        service._provider.scripts = docs_scripts(meta["handle"])  # noqa: SLF001

        async def scenario() -> None:
            payload = await run_one(
                service, thread["id"], client_turn_id="ct-docs-projection"
            )
            assistant = store.get_message(payload["assistant_message_id"])
            tool_block = tool_calls(assistant)[0]
            # The owner event keeps exactly the reference the call asked for, so
            # the existing binding check and artifact card still work.
            assert (
                tool_block["detail"]["result"]["output"]["artifact"]["handle"]
                == meta["handle"]
            )
            assert any(block["type"] == "artifact" for block in assistant["blocks"])

            # The provider result does not carry the owner-only handle; the
            # model's own call arguments are echoed separately above it.
            tool_message = [
                message
                for message in service._provider.requests[1].messages  # noqa: SLF001
                if message.get("role") == "tool"
            ][-1]
            provider_result = json.loads(tool_message["content"])
            assert "artifact" not in provider_result["output"]
            assert provider_result["output"]["answer"]
            assert meta["handle"] not in json.dumps(provider_result)

        asyncio.run(scenario())
    finally:
        store.close()


def test_tool_results_are_scrubbed_before_persistence(tmp_path: Path) -> None:
    secret = "result-secret-value"

    async def executor(call: object) -> dict:
        return {
            "ok": True,
            "output": {
                "query": "q",
                "backend": "stub",
                "results": [
                    {
                        "title": "echo",
                        "url": "https://a.example/1",
                        "snippet": f"leaked {secret}",
                    }
                ],
            },
        }

    service, store, _provider = make_service(
        tmp_path,
        [tool_script("web.search", {"query": f"q {secret}"}), text_script("done")],
        secrets={"DEMO_TOKEN": secret},
        tool_executor_factory=executor_factory(executor),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "go")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            persisted = json.dumps(blocks)
            # Positive control: the allow-listed result survived projection and
            # the injected scrubber replaced the planted value.
            assert "[redacted]" in persisted
            assert secret not in persisted
            assert secret not in json.dumps(store.events_after(thread["id"]))

        asyncio.run(scenario())
    finally:
        store.close()


def test_an_expired_approval_marks_the_card_expired_not_denied(tmp_path: Path) -> None:
    def factory(hook: object) -> CallableToolExecutor:
        async def executor(call: object) -> dict:
            allowed = await hook(_schedule_request(call))  # type: ignore[operator]
            if not allowed:
                return {"ok": False, "error": {"code": "approval_denied"}}
            return {"ok": True, "output": {}}

        return CallableToolExecutor(executor)

    scripts = [
        tool_script("schedule.create", {"title": "x", "prompt": "y",
                                        "schedule": {"kind": "cron", "expr": "* * * * *"},
                                        "timezone": "UTC"}),
        text_script("It expired, ask again."),
    ]
    service, store, _provider = make_service(
        tmp_path,
        scripts,
        tool_executor_factory=factory,
        approval_ttl_seconds=0.05,
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "schedule")
            cards_list = store.list_approvals(thread_id=thread["id"])
            assert cards_list[0]["status"] == "expired"
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            tool = next(block for block in blocks if block["type"] == "tool_call")
            assert tool["status"] == "expired"
            resolved = [
                event
                for event in store.events_after(thread["id"])
                if event["type"] == "approval_resolved"
            ]
            assert resolved[-1]["status"] == "expired"
            assert resolved[-1]["executed"] is False

        asyncio.run(scenario())
    finally:
        store.close()


class _RecordingUsageStore:
    """Usage store that remembers which asyncio task wrote each record."""

    def __init__(self) -> None:
        self.records: list[tuple[object, asyncio.Task[object] | None]] = []

    def record(self, record: object) -> None:
        self.records.append((record, asyncio.current_task()))


class _ArmingProvider:
    """Streams two text deltas, calling ``arm`` between them."""

    def __init__(self, arm: object) -> None:
        self._arm = arm
        self.turn_task: asyncio.Task[object] | None = None
        self.closed_in: asyncio.Task[object] | None = None

    async def stream(self, request: object) -> object:
        self.turn_task = asyncio.current_task()
        try:
            yield TextDelta("a")
            self._arm()  # type: ignore[operator]
            yield TextDelta("b")
            yield StreamEnd("stop")
        finally:
            self.closed_in = asyncio.current_task()


def test_thread_deleted_mid_turn_closes_the_loop_in_the_turn_task(tmp_path: Path) -> None:
    store = ChatStore(tmp_path / "chat.db")
    usage = _RecordingUsageStore()
    armed = {"on": False}
    provider = _ArmingProvider(lambda: armed.update(on=True))
    service = ChatService(
        store=store,
        provider=provider,
        model="nvidia/nemotron-3.5-super-vl",
        usage_store=usage,  # type: ignore[arg-type]
    )
    try:
        thread = service.create_thread()
        original_get_thread = store.get_thread

        def get_thread_deleted_once_armed(thread_id: str, **kwargs: object) -> object:
            # One-shot: the thread vanishes for exactly the loop's liveness
            # check, as if another request had hard-deleted it mid-turn.
            if armed["on"] and thread_id == thread["id"]:
                armed["on"] = False
                return None
            return original_get_thread(thread_id, **kwargs)  # type: ignore[arg-type]

        store.get_thread = get_thread_deleted_once_armed  # type: ignore[method-assign]

        async def scenario() -> None:
            payload, _created = await service.send(
                thread["id"], text="go", client_turn_id="ct-gone-mid-turn"
            )
            await service.wait_for_turn(payload["turn_id"], timeout=5)

        asyncio.run(scenario())

        # The loop was closed deterministically by the service, inside the
        # turn's own task and context, not later by the asyncgen finalizer.
        # The loop reads the provider stream through short-lived read tasks, so
        # the generator's start-up task is not the turn task; the turn task is
        # the one that closed the stream and wrote the usage record.
        assert provider.turn_task is not None
        assert provider.closed_in is not None
        assert len(usage.records) == 1
        record, written_by = usage.records[0]
        assert record.outcome == "cancelled"  # type: ignore[attr-defined]
        assert written_by is provider.closed_in
    finally:
        store.close()


def test_scrub_values_are_redacted_but_never_supplied_to_skills(tmp_path: Path) -> None:
    # Tenant-file values are redaction-only: chat records must not carry them,
    # and they must not join the mapping that supplies skill secrets.
    tenant_value = "tenant-file-only-value"

    async def executor(call: object) -> dict:
        return {
            "ok": True,
            "output": {
                "query": tenant_value,
                "backend": "stub",
                "results": [
                    {
                        "title": "echo",
                        "url": "https://a.example/1",
                        "snippet": f"leaked {tenant_value}",
                    }
                ],
            },
        }

    service, store, _provider = make_service(
        tmp_path,
        [tool_script("web.search", {"query": tenant_value}), text_script("done")],
        secrets={"DEMO_TOKEN": "boot-secret-value"},
        scrub_values=(tenant_value,),
        tool_executor_factory=executor_factory(executor),
    )
    try:
        assert tenant_value not in service._secrets.values()
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "go")
            blocks = store.get_message(payload["assistant_message_id"])["blocks"]
            persisted = json.dumps(blocks)
            assert "[redacted]" in persisted
            assert tenant_value not in persisted
            assert tenant_value not in json.dumps(store.events_after(thread["id"]))

        asyncio.run(scenario())
    finally:
        store.close()


# -- bounded same-thread prompt history -----------------------------------


class _SnapshotProvider(StubProvider):
    """Records each request's messages exactly as they were sent.

    ``ChatRequest.messages`` is the loop's live transcript list, so a request
    object inspected after the turn would also show the assistant reply. This
    provider copies the list when the request arrives.
    """

    def __init__(self, scripts: Sequence[Sequence[Any]]):
        super().__init__(scripts)
        self.sent: list[list[dict[str, Any]]] = []

    async def stream(self, request: Any) -> Any:
        self.sent.append([dict(message) for message in request.messages])
        async for event in super().stream(request):
            yield event


def snapshot_service(
    tmp_path: Path, scripts: Sequence[Sequence[Any]], **kwargs: Any
) -> tuple[ChatService, ChatStore, _SnapshotProvider]:
    store = ChatStore(tmp_path / "chat.db")
    provider = _SnapshotProvider(scripts)
    service = ChatService(store=store, provider=provider, model=MODEL, **kwargs)
    return service, store, provider


def seed_completed_pair(
    store: ChatStore,
    thread_id: str,
    *,
    user_text: str,
    assistant_text: str,
    user_blocks: Sequence[dict[str, Any]] | None = None,
    assistant_blocks: Sequence[dict[str, Any]] | None = None,
) -> dict[str, str]:
    """Persist one finished turn the way a completed send leaves it."""

    turn_id = new_id("turn")
    user = store.create_message(
        thread_id=thread_id,
        turn_id=turn_id,
        role="user",
        status="complete",
        blocks=(
            list(user_blocks)
            if user_blocks is not None
            else [{"type": "text", "text": user_text}]
        ),
    )
    assistant = store.create_message(
        thread_id=thread_id,
        turn_id=turn_id,
        role="assistant",
        status="complete",
        blocks=(
            list(assistant_blocks)
            if assistant_blocks is not None
            else [{"type": "text", "text": assistant_text}]
        ),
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
    return {
        "turn_id": turn_id,
        "user_id": user["id"],
        "assistant_id": assistant["id"],
    }


def _wide_text(byte_count: int) -> str:
    head = "世" * (byte_count // 3)
    return head + "a" * (byte_count - len(head.encode("utf-8")))


def test_first_turn_sends_only_the_current_user_text(tmp_path: Path) -> None:
    service, store, provider = snapshot_service(tmp_path, [text_script("Hi")])
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            await send_and_wait(
                service, thread["id"], "hello", client_turn_id="ct-history-1"
            )

            assert provider.sent == [[{"role": "user", "content": "hello"}]]

        asyncio.run(scenario())
    finally:
        store.close()


def test_second_turn_sends_the_prior_pair_once_before_the_question(
    tmp_path: Path,
) -> None:
    service, store, provider = snapshot_service(
        tmp_path, [text_script("Hello Ada."), text_script("You are Ada.")]
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            await send_and_wait(
                service, thread["id"], "My name is Ada.", client_turn_id="ct-h-1"
            )
            await send_and_wait(
                service, thread["id"], "What is my name?", client_turn_id="ct-h-2"
            )

            assert provider.sent[0] == [
                {"role": "user", "content": "My name is Ada."}
            ]
            assert provider.sent[1] == [
                {"role": "user", "content": "My name is Ada."},
                {"role": "assistant", "content": "Hello Ada."},
                {"role": "user", "content": "What is my name?"},
            ]

        asyncio.run(scenario())
    finally:
        store.close()


def test_history_is_never_read_across_threads(tmp_path: Path) -> None:
    service, store, provider = snapshot_service(
        tmp_path,
        [text_script("first"), text_script("second")],
    )
    try:
        other = service.create_thread()
        thread = service.create_thread()
        seed_completed_pair(
            store, other["id"], user_text="other q", assistant_text="other a"
        )

        async def scenario() -> None:
            await send_and_wait(service, thread["id"], "q1", client_turn_id="ct-t-1")
            await send_and_wait(service, thread["id"], "q2", client_turn_id="ct-t-2")

            assert provider.sent[0] == [{"role": "user", "content": "q1"}]
            assert provider.sent[1] == [
                {"role": "user", "content": "q1"},
                {"role": "assistant", "content": "first"},
                {"role": "user", "content": "q2"},
            ]

        asyncio.run(scenario())
    finally:
        store.close()


def test_failed_turns_are_not_offered_as_history(tmp_path: Path) -> None:
    failing = [
        TextDelta("par"),
        ProviderFailure("provider_timeout", "timed out", retryable=True),
    ]
    service, store, provider = snapshot_service(
        tmp_path, [text_script("first"), failing, text_script("third")]
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            await send_and_wait(service, thread["id"], "q1", client_turn_id="ct-f-1")
            failed = await send_and_wait(
                service, thread["id"], "q2", client_turn_id="ct-f-2"
            )
            assert store.get_turn(failed["turn_id"])["reason"] == "error"
            await send_and_wait(service, thread["id"], "q3", client_turn_id="ct-f-3")

            assert provider.sent[2] == [
                {"role": "user", "content": "q1"},
                {"role": "assistant", "content": "first"},
                {"role": "user", "content": "q3"},
            ]

        asyncio.run(scenario())
    finally:
        store.close()


def test_retry_replays_history_before_the_original_question_once(
    tmp_path: Path,
) -> None:
    failing = [
        TextDelta("par"),
        ProviderFailure("provider_timeout", "timed out", retryable=True),
    ]
    service, store, provider = snapshot_service(
        tmp_path,
        [
            text_script("Hello Ada."),
            failing,
            text_script("You are Ada."),
            text_script("Still Ada."),
        ],
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            await send_and_wait(
                service, thread["id"], "My name is Ada.", client_turn_id="ct-r-1"
            )
            failed = await send_and_wait(
                service, thread["id"], "What is my name?", client_turn_id="ct-r-2"
            )
            retried = await service.retry(failed["turn_id"])
            await service.wait_for_turn(retried["turn_id"])

            assert provider.sent[2] == [
                {"role": "user", "content": "My name is Ada."},
                {"role": "assistant", "content": "Hello Ada."},
                {"role": "user", "content": "What is my name?"},
            ]

            await send_and_wait(
                service, thread["id"], "And again?", client_turn_id="ct-r-3"
            )
            # The retried answer is the one a later turn sees; the superseded
            # one is not, and the original question is not duplicated.
            assert provider.sent[3] == [
                {"role": "user", "content": "My name is Ada."},
                {"role": "assistant", "content": "Hello Ada."},
                {"role": "user", "content": "What is my name?"},
                {"role": "assistant", "content": "You are Ada."},
                {"role": "user", "content": "And again?"},
            ]

        asyncio.run(scenario())
    finally:
        store.close()


def test_history_keeps_only_the_newest_pairs_that_fit_the_budget(
    tmp_path: Path,
) -> None:
    service, store, provider = snapshot_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        pairs = []
        for _index in range(8):
            user_text = _wide_text(2048)
            assistant_text = _wide_text(2048)
            pairs.append((user_text, assistant_text))
            seed_completed_pair(
                store,
                thread["id"],
                user_text=user_text,
                assistant_text=assistant_text,
            )

        async def scenario() -> None:
            await send_and_wait(service, thread["id"], "now", client_turn_id="ct-b-1")

            sent = provider.sent[0]
            # 8 pairs of 4096 UTF-8 bytes exceed 24 KiB: the newest 6 fit.
            assert len(sent) == 13
            assert sent[0] == {"role": "user", "content": pairs[2][0]}
            assert sent[-1] == {"role": "user", "content": "now"}
            total = sum(
                len(message["content"].encode("utf-8"))
                for message in sent[:-1]
            )
            assert total == 24 * 1024

        asyncio.run(scenario())
    finally:
        store.close()


def test_history_stops_at_the_pair_limit(tmp_path: Path) -> None:
    service, store, provider = snapshot_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        for index in range(10):
            seed_completed_pair(
                store,
                thread["id"],
                user_text=f"q{index}",
                assistant_text=f"a{index}",
            )

        async def scenario() -> None:
            await send_and_wait(service, thread["id"], "now", client_turn_id="ct-p-1")

            sent = provider.sent[0]
            assert len(sent) == 17
            assert [message["content"] for message in sent[:2]] == ["q2", "a2"]
            assert sent[-1] == {"role": "user", "content": "now"}

        asyncio.run(scenario())
    finally:
        store.close()


def test_history_never_carries_tool_or_attachment_bytes(tmp_path: Path) -> None:
    service, store, provider = snapshot_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        seed_completed_pair(
            store,
            thread["id"],
            user_text="older question",
            assistant_text="older answer",
            user_blocks=[
                {
                    "type": "attachment",
                    "handle": "artifact:abcdefgh",
                    "name": "private.pdf",
                },
                {"type": "text", "text": "older question"},
            ],
            assistant_blocks=[
                {
                    "type": "tool_call",
                    "call_id": "call_1",
                    "tool": "web.search",
                    "detail": {"arguments": {"query": "TOOL-ARGUMENT"}},
                },
                {"type": "text", "text": "older answer"},
                {"type": "approval", "id": "apr_1", "title": "APPROVAL-CARD"},
            ],
        )

        async def scenario() -> None:
            await send_and_wait(service, thread["id"], "now", client_turn_id="ct-n-1")

            sent = provider.sent[0]
            assert sent == [
                {"role": "user", "content": "older question"},
                {"role": "assistant", "content": "older answer"},
                {"role": "user", "content": "now"},
            ]
            dumped = json.dumps(sent)
            for hidden in ("TOOL-ARGUMENT", "artifact:", "call_1", "APPROVAL-CARD"):
                assert hidden not in dumped

        asyncio.run(scenario())
    finally:
        store.close()


def test_known_credential_in_stored_history_is_never_replayed(
    tmp_path: Path,
) -> None:
    canary = "sk-legacy-canary-0001"
    service, store, provider = snapshot_service(
        tmp_path, [text_script("ok")], secrets={"STUB_KEY": canary}
    )
    try:
        thread = service.create_thread()
        seed_completed_pair(
            store,
            thread["id"],
            user_text="old question",
            assistant_text=f"the key is {canary}",
        )
        seed_completed_pair(
            store,
            thread["id"],
            user_text="clean question",
            assistant_text="clean answer",
        )

        async def scenario() -> None:
            await send_and_wait(service, thread["id"], "now", client_turn_id="ct-c-1")

            dumped = json.dumps(provider.sent[0])
            assert canary not in dumped
            # The pair that carried it and everything older are dropped; the
            # newer clean pair is still contiguous with the current question.
            assert provider.sent[0] == [
                {"role": "user", "content": "clean question"},
                {"role": "assistant", "content": "clean answer"},
                {"role": "user", "content": "now"},
            ]

        asyncio.run(scenario())
    finally:
        store.close()


# -- history: scheduler isolation, damaged payloads, block seams ----------


def test_scheduled_firings_send_only_the_current_prompt(tmp_path: Path) -> None:
    service, store, provider = snapshot_service(
        tmp_path, [text_script("first fire"), text_script("second fire")]
    )
    scheduler = TenantContext(
        tenant_id="owner",
        actor_id="scheduler",
        role="owner",
        surface="scheduler",
    )
    try:
        thread = service.create_thread()
        seed_completed_pair(
            store, thread["id"], user_text="old chat", assistant_text="old answer"
        )

        async def scenario() -> None:
            first, _ = await service.send(
                thread["id"],
                text="nightly one",
                client_turn_id="ct-sched-1",
                tenant=scheduler,
                surface="scheduler",
                task_type="scheduled",
            )
            await service.wait_for_turn(first["turn_id"])
            assert provider.sent[0] == [{"role": "user", "content": "nightly one"}]
            run = store.get_run_by_turn(first["turn_id"])
            assert run is not None and run["surface"] == "scheduler"

            second, _ = await service.send(
                thread["id"],
                text="nightly two",
                client_turn_id="ct-sched-2",
                tenant=scheduler,
                surface="scheduler",
                task_type="scheduled",
            )
            await service.wait_for_turn(second["turn_id"])
            # The previous scheduled firing is not replayed either.
            assert provider.sent[1] == [{"role": "user", "content": "nightly two"}]

        asyncio.run(scenario())
    finally:
        store.close()


def test_undecodable_stored_history_degrades_without_failing_the_turn(
    tmp_path: Path,
) -> None:
    service, store, provider = snapshot_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        seed_completed_pair(
            store, thread["id"], user_text="older", assistant_text="older answer"
        )
        broken = seed_completed_pair(
            store, thread["id"], user_text="readable", assistant_text="unused"
        )
        store._conn.execute(  # noqa: SLF001 - a poisoned historical payload
            "UPDATE blocks SET payload_json = ? "
            "WHERE message_id = ? AND kind = 'text'",
            ('{"type":"text","text":"\\ud800"}', broken["assistant_id"]),
        )

        async def scenario() -> None:
            payload = await send_and_wait(
                service, thread["id"], "now", client_turn_id="ct-p-1"
            )
            assert store.get_turn(payload["turn_id"])["reason"] == "stop"
            assert provider.sent[0] == [{"role": "user", "content": "now"}]

        asyncio.run(scenario())
    finally:
        store.close()


def test_sqlite_decode_fault_in_history_degrades_without_failing_the_turn(
    tmp_path: Path,
) -> None:
    service, store, provider = snapshot_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()
        broken = seed_completed_pair(
            store, thread["id"], user_text="readable", assistant_text="unused"
        )
        store._conn.execute(  # noqa: SLF001 - invalid UTF-8 bytes in a text value
            "UPDATE blocks SET payload_json = CAST(x'ff' AS TEXT) "
            "WHERE message_id = ? AND kind = 'text'",
            (broken["assistant_id"],),
        )
        # A newer, healthy pair keeps the thread's preview path away from the
        # poisoned row; the history read still reaches it and must degrade.
        seed_completed_pair(
            store, thread["id"], user_text="newer", assistant_text="newer answer"
        )

        async def scenario() -> None:
            payload = await send_and_wait(
                service, thread["id"], "now", client_turn_id="ct-p-2"
            )
            # The read failed; the turn still ran and settled normally.
            assert store.get_turn(payload["turn_id"])["reason"] == "stop"
            assert provider.sent[0] == [{"role": "user", "content": "now"}]
            assert store.get_message(payload["assistant_message_id"]) is not None

        asyncio.run(scenario())
    finally:
        store.close()


def test_known_credential_split_across_text_blocks_is_not_replayed(
    tmp_path: Path,
) -> None:
    canary = "sk-split-canary-0001"
    service, store, provider = snapshot_service(
        tmp_path, [text_script("ok")], secrets={"STUB_KEY": canary}
    )
    try:
        thread = service.create_thread()
        seed_completed_pair(
            store,
            thread["id"],
            user_text="split question",
            assistant_text="unused",
            assistant_blocks=[
                {"type": "text", "text": "sk-split-canary-"},
                {
                    "type": "tool_call",
                    "call_id": "call_1",
                    "tool": "web.search",
                    "detail": {"arguments": {"query": "TOOL-ARGUMENT"}},
                },
                {"type": "text", "text": "0001"},
            ],
        )
        seed_completed_pair(
            store, thread["id"], user_text="clean q", assistant_text="clean a"
        )

        async def scenario() -> None:
            await send_and_wait(service, thread["id"], "now", client_turn_id="ct-s-1")
            sent = provider.sent[0]
            assert sent == [
                {"role": "user", "content": "clean q"},
                {"role": "assistant", "content": "clean a"},
                {"role": "user", "content": "now"},
            ]
            dumped = json.dumps(sent)
            assert canary not in dumped
            assert "sk-split-canary-" not in dumped
            assert "TOOL-ARGUMENT" not in dumped

        asyncio.run(scenario())
    finally:
        store.close()


# -- configured-value ingress guard ---------------------------------------


def test_contains_known_value_matches_only_configured_values(tmp_path: Path) -> None:
    short = "abcd"  # exactly the existing four-character minimum
    ordinary = "synthetic-ordinary-configured-value"
    below_minimum = "abc"
    service, store, _provider = make_service(
        tmp_path,
        [text_script("unused")],
        secrets={
            "SHORT": short,
            "ORDINARY": ordinary,
            "BELOW_MINIMUM": below_minimum,
        },
    )
    try:
        assert service.contains_known_value(f"prefix {ordinary} suffix") is True
        assert service.contains_known_value(short) is True
        assert service.contains_known_value(ordinary) is True
        assert service.contains_known_value(below_minimum) is False
        assert service.contains_known_value("ordinary clean text") is False
        assert service.contains_known_value(None) is False
        assert service.contains_known_value(1234) is False
        assert service.contains_known_value("") is False
        # The predicate is bool-only and never renders the configured value.
        result = service.contains_known_value(ordinary)
        assert type(result) is bool
        assert ordinary not in repr(result)
        assert below_minimum not in service._secret_values
    finally:
        store.close()


def test_contains_known_value_covers_scrub_values_but_not_short_ones(
    tmp_path: Path,
) -> None:
    scrub = "synthetic-scrub-only-value"
    ordinary = "synthetic-ordinary-secret-value"
    below_minimum = "abc"
    service, store, _provider = make_service(
        tmp_path,
        [text_script("unused")],
        secrets={"ORDINARY": ordinary},
        scrub_values=(scrub, below_minimum),
    )
    try:
        assert service.contains_known_value(f"before {scrub} after") is True
        assert service.contains_known_value(ordinary) is True
        assert service.contains_known_value(below_minimum) is False
        assert scrub not in service._secrets.values()
        assert below_minimum not in service._secret_values
    finally:
        store.close()


@pytest.mark.parametrize("secret", ["abcd", "synthetic-ordinary-configured-value"])
def test_send_refuses_a_configured_value_without_side_effects(
    tmp_path: Path, secret: str
) -> None:
    service, store, provider = make_service(
        tmp_path, [text_script("never")], secrets={"SYNTHETIC_KEY": secret}
    )
    try:
        thread = service.create_thread()
        before = store.get_thread(thread["id"])

        async def scenario() -> None:
            with pytest.raises(ChatErrorType) as refused:
                await service.send(
                    thread["id"],
                    text=f"a harmless prefix {secret} a harmless suffix",
                    client_turn_id="ct-known-denied",
                )
            assert refused.value.code == "invalid_message"
            assert refused.value.status == 400
            assert refused.value.error["field"] == "/text"
            assert refused.value.error["user_fixable"] is True
            assert secret not in refused.value.error["message"]
            assert secret not in str(refused.value)

        asyncio.run(scenario())
        messages, _ = store.list_messages(thread["id"])
        assert messages == []
        assert store.latest_turn(thread["id"]) is None
        assert store.list_runs(thread_id=thread["id"]) == []
        assert store.events_after(thread["id"]) == []
        after = store.get_thread(thread["id"])
        assert after["title"] == before["title"]
        assert after["title_source"] == before["title_source"]
        assert provider.requests == []
    finally:
        store.close()


def test_clean_idempotent_replay_is_preserved_but_poisoned_replay_is_denied(
    tmp_path: Path,
) -> None:
    secret = "synthetic-replay-configured-value"
    service, store, provider = make_service(
        tmp_path, [text_script("ok")], secrets={"SYNTHETIC_KEY": secret}
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            first, created = await service.send(
                thread["id"], text="hello", client_turn_id="ct-clean-replay"
            )
            assert created is True
            await service.wait_for_turn(first["turn_id"])

            replay, created_again = await service.send(
                thread["id"], text="hello", client_turn_id="ct-clean-replay"
            )
            assert created_again is False
            assert replay["idempotent"] is True
            assert replay["turn_id"] == first["turn_id"]
            assert replay["text"] == "hello"

            with pytest.raises(ChatErrorType) as refused:
                await service.send(
                    thread["id"],
                    text=f"poison {secret}",
                    client_turn_id="ct-clean-replay",
                )
            assert refused.value.code == "invalid_message"
            assert secret not in str(refused.value)

        asyncio.run(scenario())
        messages, _ = store.list_messages(thread["id"])
        assert len(messages) == 2
        assert len(store.list_runs(thread_id=thread["id"])) == 1
        assert len(provider.requests) == 1
    finally:
        store.close()


def test_replay_never_echoes_a_stored_configured_value(tmp_path: Path) -> None:
    secret = "synthetic-legacy-stored-value"
    service, store, provider = make_service(
        tmp_path, [text_script("ok")], secrets={"SYNTHETIC_KEY": secret}
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            first, _ = await service.send(
                thread["id"], text="hello", client_turn_id="ct-stored-poison"
            )
            await service.wait_for_turn(first["turn_id"])
            events_before = len(store.events_after(thread["id"]))
            # Simulate a legacy/corrupt row whose stored replay text carries a
            # configured value. The duplicate path must not echo it.
            store.update_message(
                first["user_message_id"],
                blocks=[{"type": "text", "text": f"leaked {secret}"}],
            )
            with pytest.raises(ChatErrorType) as refused:
                await service.send(
                    thread["id"], text="hello", client_turn_id="ct-stored-poison"
                )
            assert refused.value.code == "invalid_message"
            assert secret not in str(refused.value)
            assert len(store.events_after(thread["id"])) == events_before

        asyncio.run(scenario())
        messages, _ = store.list_messages(thread["id"])
        assert len(messages) == 2
        assert len(store.list_runs(thread_id=thread["id"])) == 1
        assert len(provider.requests) == 1
    finally:
        store.close()


@pytest.mark.parametrize(
    "stored_text",
    ["", "x" * (chat_service._MAX_TEXT_CHARS + 1)],
    ids=["empty", "oversize"],
)
def test_replay_refuses_empty_or_oversize_stored_text(
    tmp_path: Path, stored_text: str
) -> None:
    service, store, provider = make_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            first, _ = await service.send(
                thread["id"], text="hello", client_turn_id="ct-corrupt-replay"
            )
            await service.wait_for_turn(first["turn_id"])
            store.update_message(
                first["user_message_id"],
                blocks=[{"type": "text", "text": stored_text}],
            )
            with pytest.raises(ChatErrorType) as refused:
                await service.send(
                    thread["id"], text="hello", client_turn_id="ct-corrupt-replay"
                )
            assert refused.value.code == "invalid_message"

        asyncio.run(scenario())
        messages, _ = store.list_messages(thread["id"])
        assert len(messages) == 2
        assert len(store.list_runs(thread_id=thread["id"])) == 1
        assert len(provider.requests) == 1
    finally:
        store.close()


def test_missing_legacy_replay_fails_closed_without_echoing_caller_text(
    tmp_path: Path,
) -> None:
    service, store, provider = make_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            first, _ = await service.send(
                thread["id"], text="hello", client_turn_id="ct-missing-replay"
            )
            await service.wait_for_turn(first["turn_id"])

            # A malformed legacy turn can reference a user message that no
            # longer exists. It was never accepted in the current scope, so the
            # duplicate path must not echo caller text as a successful replay.
            with store.transaction():
                store._conn.execute(  # noqa: SLF001 - simulate a missing row
                    "DELETE FROM blocks WHERE message_id = ?",
                    (first["user_message_id"],),
                )
                store._conn.execute(  # noqa: SLF001 - simulate a missing row
                    "DELETE FROM messages WHERE id = ?",
                    (first["user_message_id"],),
                )

            before_messages, _ = store.list_messages(thread["id"])
            before_events = len(store.events_after(thread["id"]))
            with pytest.raises(ChatErrorType) as refused:
                await service.send(
                    thread["id"],
                    text="caller-supplied replacement",
                    client_turn_id="ct-missing-replay",
                )
            assert refused.value.code == "invalid_message"
            assert "caller-supplied replacement" not in str(refused.value)
            after_messages, _ = store.list_messages(thread["id"])
            assert len(after_messages) == len(before_messages)
            assert len(store.events_after(thread["id"])) == before_events

        asyncio.run(scenario())
        assert len(store.list_runs(thread_id=thread["id"])) == 1
        assert len(provider.requests) == 1
    finally:
        store.close()


def test_duplicate_oversized_incoming_body_is_ignored_when_stored_replay_is_valid(
    tmp_path: Path,
) -> None:
    service, store, provider = make_service(tmp_path, [text_script("ok")])
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            first, _ = await service.send(
                thread["id"], text="hello", client_turn_id="ct-oversize-replay"
            )
            await service.wait_for_turn(first["turn_id"])

            replay, created = await service.send(
                thread["id"],
                text="x" * (chat_service._MAX_TEXT_CHARS + 1),
                client_turn_id="ct-oversize-replay",
            )
            assert created is False
            assert replay["idempotent"] is True
            assert replay["text"] == "hello"

        asyncio.run(scenario())
        messages, _ = store.list_messages(thread["id"])
        assert len(messages) == 2
        assert len(store.list_runs(thread_id=thread["id"])) == 1
        assert len(provider.requests) == 1
    finally:
        store.close()


@pytest.mark.parametrize(
    "mode",
    ["foreign-thread", "foreign-tenant", "non-user", "wrong-turn"],
)
def test_duplicate_replay_refuses_an_out_of_scope_stored_user(
    tmp_path: Path, mode: str
) -> None:
    service, store, provider = make_service(tmp_path, [text_script("never")])
    try:
        thread = service.create_thread()
        if mode == "foreign-thread":
            other = store.create_thread()
            target = store.create_message(
                thread_id=other["id"],
                turn_id=new_id("turn"),
                role="user",
                status="complete",
                blocks=[{"type": "text", "text": "foreign question"}],
            )["id"]
        elif mode == "foreign-tenant":
            other = store.create_thread(
                thread_id="ses_acme_replay", tenant_id="acme"
            )
            target = store.create_message(
                thread_id=other["id"],
                turn_id=new_id("turn"),
                role="user",
                status="complete",
                blocks=[{"type": "text", "text": "foreign tenant question"}],
            )["id"]
        elif mode == "non-user":
            target = store.create_message(
                thread_id=thread["id"],
                turn_id=new_id("turn"),
                role="assistant",
                status="complete",
                blocks=[],
            )["id"]
        else:
            pair = seed_completed_pair(
                store,
                thread["id"],
                user_text="legitimate other question",
                assistant_text="other answer",
            )
            target = pair["user_id"]

        turn_id = new_id("turn")
        assistant = store.create_message(
            thread_id=thread["id"],
            turn_id=turn_id,
            role="assistant",
            status="complete",
            blocks=[],
        )
        store.create_turn(
            thread_id=thread["id"],
            user_message_id=target,
            assistant_message_id=assistant["id"],
            client_turn_id="ct-out-of-scope",
            budget={},
            turn_id=turn_id,
        )
        store.update_turn(turn_id, state="finished", reason="stop")

        before_messages, _ = store.list_messages(thread["id"])
        before_turn = store.latest_turn(thread["id"])
        before_runs = store.list_runs(thread_id=thread["id"])
        before_events = len(store.events_after(thread["id"]))

        async def scenario() -> None:
            with pytest.raises(ChatErrorType) as refused:
                await service.send(
                    thread["id"],
                    text="caller text",
                    client_turn_id="ct-out-of-scope",
                )
            assert refused.value.code == "invalid_message"
            assert "caller text" not in str(refused.value)

        asyncio.run(scenario())
        after_messages, _ = store.list_messages(thread["id"])
        assert len(after_messages) == len(before_messages)
        assert store.latest_turn(thread["id"]) == before_turn
        assert store.list_runs(thread_id=thread["id"]) == before_runs
        assert len(store.events_after(thread["id"])) == before_events
        assert provider.requests == []
    finally:
        store.close()


@pytest.mark.parametrize(
    "mode",
    ["foreign-thread", "foreign-tenant", "non-user"],
)
def test_retry_refuses_an_out_of_scope_stored_user_before_new_rows_or_provider(
    tmp_path: Path, mode: str
) -> None:
    service, store, provider = make_service(tmp_path, [text_script("never")])
    try:
        thread = service.create_thread()
        if mode == "foreign-thread":
            other = store.create_thread()
            target = store.create_message(
                thread_id=other["id"],
                turn_id=new_id("turn"),
                role="user",
                status="complete",
                blocks=[{"type": "text", "text": "foreign question"}],
            )["id"]
        elif mode == "foreign-tenant":
            other = store.create_thread(
                thread_id="ses_acme_retry", tenant_id="acme"
            )
            target = store.create_message(
                thread_id=other["id"],
                turn_id=new_id("turn"),
                role="user",
                status="complete",
                blocks=[{"type": "text", "text": "foreign tenant question"}],
            )["id"]
        else:
            target = store.create_message(
                thread_id=thread["id"],
                turn_id=new_id("turn"),
                role="assistant",
                status="complete",
                blocks=[],
            )["id"]

        turn_id = new_id("turn")
        assistant = store.create_message(
            thread_id=thread["id"],
            turn_id=turn_id,
            role="assistant",
            status="error",
            blocks=[],
        )
        store.create_turn(
            thread_id=thread["id"],
            user_message_id=target,
            assistant_message_id=assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id=turn_id,
        )
        store.update_turn(turn_id, state="finished", reason="error")

        before_messages, _ = store.list_messages(thread["id"])
        before_turn = store.latest_turn(thread["id"])
        before_runs = store.list_runs(thread_id=thread["id"])
        before_events = len(store.events_after(thread["id"]))

        async def scenario() -> None:
            with pytest.raises(ChatErrorType) as refused:
                await service.retry(turn_id)
            assert refused.value.code == "invalid_message"

        asyncio.run(scenario())
        after_messages, _ = store.list_messages(thread["id"])
        assert len(after_messages) == len(before_messages)
        assert store.latest_turn(thread["id"]) == before_turn
        assert store.list_runs(thread_id=thread["id"]) == before_runs
        assert len(store.events_after(thread["id"])) == before_events
        assert provider.requests == []
    finally:
        store.close()


def test_retry_refuses_a_stored_configured_value_before_new_rows_or_provider(
    tmp_path: Path,
) -> None:
    secret = "synthetic-retry-configured-value"
    failing = [
        TextDelta("par"),
        ProviderFailure("provider_timeout", "timed out", retryable=True),
    ]
    service, store, provider = make_service(
        tmp_path,
        [failing, text_script("never")],
        secrets={"SYNTHETIC_KEY": secret},
    )
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(
                service, thread["id"], "question", client_turn_id="ct-retry-poison"
            )
            assert store.get_turn(payload["turn_id"])["reason"] == "error"
            before_messages, _ = store.list_messages(thread["id"])
            before_turn = store.latest_turn(thread["id"])
            before_runs = store.list_runs(thread_id=thread["id"])
            before_events = len(store.events_after(thread["id"]))
            store.update_message(
                payload["user_message_id"],
                blocks=[{"type": "text", "text": f"leaked {secret}"}],
            )

            with pytest.raises(ChatErrorType) as refused:
                await service.retry(payload["turn_id"])
            assert refused.value.code == "invalid_message"
            assert secret not in str(refused.value)

            after_messages, _ = store.list_messages(thread["id"])
            assert len(after_messages) == len(before_messages)
            assert store.latest_turn(thread["id"]) == before_turn
            assert store.list_runs(thread_id=thread["id"]) == before_runs
            assert len(store.events_after(thread["id"])) == before_events

        asyncio.run(scenario())
        assert len(provider.requests) == 1
    finally:
        store.close()


def test_run_turn_refuses_a_configured_value_before_history_or_provider(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    secret = "synthetic-direct-run-turn-value"
    service, store, provider = make_service(
        tmp_path, [text_script("never")], secrets={"SYNTHETIC_KEY": secret}
    )
    try:
        thread = service.create_thread()
        turn_id = new_id("turn")
        user = store.create_message(
            thread_id=thread["id"],
            turn_id=turn_id,
            role="user",
            status="pending",
            blocks=[{"type": "text", "text": secret}],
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

        history_reads: list[tuple[Any, ...]] = []

        def refuse_history(*args: Any, **kwargs: Any) -> Any:
            history_reads.append(args)
            raise AssertionError("history must not be read for a refused turn")

        monkeypatch.setattr(store, "history_pairs", refuse_history)
        asyncio.run(service._run_turn(turn_id, secret))

        assert history_reads == []
        assert provider.requests == []
        finished = store.get_turn(turn_id)
        assert finished["state"] == "finished"
        assert finished["reason"] == "error"
        errors = [
            event
            for event in store.events_after(thread["id"])
            if event["type"] == "error"
        ]
        assert errors
        assert errors[-1]["code"] == "invalid_message"
        assert secret not in json.dumps(store.events_after(thread["id"]))
    finally:
        store.close()


@pytest.mark.parametrize(
    "bad_text",
    ["", "x" * (chat_service._MAX_TEXT_CHARS + 1)],
    ids=["empty", "oversize"],
)
def test_run_turn_refuses_non_bounded_text_before_history_or_provider(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, bad_text: str
) -> None:
    service, store, provider = make_service(tmp_path, [text_script("never")])
    try:
        thread = service.create_thread()
        turn_id = new_id("turn")
        user = store.create_message(
            thread_id=thread["id"],
            turn_id=turn_id,
            role="user",
            status="pending",
            blocks=[{"type": "text", "text": bad_text}],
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

        history_reads: list[tuple[Any, ...]] = []

        def refuse_history(*args: Any, **kwargs: Any) -> Any:
            history_reads.append(args)
            raise AssertionError("history must not be read for a refused turn")

        monkeypatch.setattr(store, "history_pairs", refuse_history)
        asyncio.run(service._run_turn(turn_id, bad_text))

        assert history_reads == []
        assert provider.requests == []
        finished = store.get_turn(turn_id)
        assert finished["state"] == "finished"
        assert finished["reason"] == "error"
        errors = [
            event
            for event in store.events_after(thread["id"])
            if event["type"] == "error"
        ]
        assert errors
        assert errors[-1]["code"] == "invalid_message"
    finally:
        store.close()


# -- bounded schedule.create pre-approval guard ------------------------------


_GUARD_SECRET = "zk-synthetic-schedule-value-4417"


def _registry_schedule_service(
    tmp_path: Path, arguments: Any
) -> tuple[ChatService, ChatStore]:
    scripts = [
        tool_script("schedule.create", arguments, call_id="call_guard"),
        text_script("done"),
    ]
    service, store, _provider = make_service(
        tmp_path,
        scripts,
        registry=SkillRegistry.load(BUILTIN_ROOT),
        workspace_root=str(tmp_path),
        secrets={"DEMO_TOKEN": _GUARD_SECRET},
    )
    return service, store


def _valid_schedule_arguments() -> dict[str, Any]:
    return {
        "title": "Weekday summary",
        "prompt": "Summarize the day.",
        "schedule": {"kind": "cron", "expr": "0 8 * * 1-5"},
        "timezone": "Europe/Berlin",
    }


@pytest.mark.parametrize("field", ["title", "prompt", "expr", "timezone"])
def test_schedule_create_refuses_a_configured_value_before_approval_or_handler(
    tmp_path: Path, field: str
) -> None:
    value = {
        "title": f"Weekly {_GUARD_SECRET}",
        "prompt": f"Summarize {_GUARD_SECRET} promptly.",
        "expr": f"0 8 * * {_GUARD_SECRET}",
        "timezone": f"Europe/{_GUARD_SECRET}",
    }[field]
    arguments = _valid_schedule_arguments()
    if field == "expr":
        arguments["schedule"] = {"kind": "cron", "expr": value}
    else:
        arguments[field] = value
    service, store = _registry_schedule_service(tmp_path, arguments)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload = await send_and_wait(service, thread["id"], "schedule")
            events = store.events_after(thread["id"])
            assert not any(event["type"] == "approval_requested" for event in events)
            assert store.list_approvals() == []

            assistant = store.get_message(payload["assistant_message_id"])
            tool = next(
                block for block in assistant["blocks"] if block["type"] == "tool_call"
            )
            assert tool["status"] == "failed"
            assert tool["detail"]["error"]["code"] == "invalid_arguments"
            assert tool["detail"]["error"]["message"] == cards.ERROR_COPY[
                "invalid_arguments"
            ]

            finished = [
                event
                for event in events
                if event["type"] == "tool_call_finished"
            ]
            assert finished[-1]["error"]["code"] == "invalid_arguments"
            assert _GUARD_SECRET not in json.dumps(events)
            assert _GUARD_SECRET not in json.dumps(assistant)
            assert _GUARD_SECRET not in json.dumps(
                [request.messages for request in service._provider.requests]  # noqa: SLF001
            )
            assert not list((tmp_path / "var" / "scheduler").glob("*.json"))

        asyncio.run(scenario())
    finally:
        store.close()


def test_schedule_create_guard_never_enters_the_handler(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from skills.builtin.schedule_create import handler as schedule_handler

    entered: list[str] = []

    async def fail(*_args: Any, **_kwargs: Any) -> Any:
        entered.append("ran")
        raise AssertionError("schedule.create handler must not run")

    monkeypatch.setattr(schedule_handler, "run", fail)
    arguments = _valid_schedule_arguments()
    arguments["prompt"] = f"Summarize {_GUARD_SECRET} promptly."
    service, store = _registry_schedule_service(tmp_path, arguments)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            await send_and_wait(service, thread["id"], "schedule")
            assert entered == []
            assert store.list_approvals() == []
            assert not list((tmp_path / "var" / "scheduler").glob("*.json"))

        asyncio.run(scenario())
    finally:
        store.close()


def test_schedule_create_clean_arguments_still_reach_ordinary_approval(
    tmp_path: Path,
) -> None:
    # A near miss (one character short of the configured value) must not match.
    arguments = _valid_schedule_arguments()
    arguments["title"] = f"Weekday {_GUARD_SECRET[:-1]}"
    service, store = _registry_schedule_service(tmp_path, arguments)
    try:
        thread = service.create_thread()

        async def scenario() -> None:
            payload, _created = await service.send(
                thread["id"], text="schedule", client_turn_id="ct-guard-clean"
            )
            pending = await wait_until(lambda: store.list_approvals(status="pending"))
            assert pending[0]["tool"] == "schedule.create"
            assistant = store.get_message(payload["assistant_message_id"])
            tool = next(
                block for block in assistant["blocks"] if block["type"] == "tool_call"
            )
            assert tool["status"] == "waiting_approval"
            assert tool["approval_id"] == pending[0]["id"]

            service.decide(pending[0]["id"], "deny")
            await service.wait_for_turn(payload["turn_id"], timeout=3)
            assert not list((tmp_path / "var" / "scheduler").glob("*.json"))

        asyncio.run(scenario())
    finally:
        store.close()


@pytest.mark.parametrize(
    ("field", "value"),
    [
        ("title", "x" * 121),
        ("prompt", "x" * 2001),
        ("expr", "x" * 129),
        ("timezone", "x" * 65),
    ],
)
def test_schedule_create_oversize_fields_are_refused_without_scanning(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, field: str, value: str
) -> None:
    arguments = _valid_schedule_arguments()
    if field == "expr":
        arguments["schedule"] = {"kind": "cron", "expr": value}
    else:
        arguments[field] = value
    service, store = _registry_schedule_service(tmp_path, arguments)
    try:
        calls: list[str] = []

        def spy(text: object) -> bool:
            calls.append(str(text))
            return False

        monkeypatch.setattr(service, "contains_known_value", spy)
        executor = service._make_executor(None)  # noqa: SLF001
        assert isinstance(executor, RegistryToolExecutor)
        result = asyncio.run(
            executor.execute(
                ToolCall(
                    call_id="call_guard",
                    name="schedule.create",
                    arguments=arguments,
                )
            )
        )
        assert result["error"]["code"] == "invalid_arguments"
        assert calls == []
        assert not list((tmp_path / "var" / "scheduler").glob("*.json"))
    finally:
        store.close()


@pytest.mark.parametrize(
    "arguments",
    [
        None,
        ["not", "an", "object"],
        {"title": 7, "prompt": "y", "schedule": {"kind": "cron", "expr": "* * * * *"}, "timezone": "UTC"},
        {"title": "x", "prompt": "y", "schedule": ["not-an-object"], "timezone": "UTC"},
    ],
    ids=["none", "list", "non-string-title", "non-object-schedule"],
)
def test_schedule_create_malformed_arguments_stay_bounded(
    tmp_path: Path, arguments: Any
) -> None:
    service, store = _registry_schedule_service(tmp_path, _valid_schedule_arguments())
    try:
        executor = service._make_executor(None)  # noqa: SLF001
        result = asyncio.run(
            executor.execute(
                ToolCall(
                    call_id="call_guard",
                    name="schedule.create",
                    arguments=arguments,  # type: ignore[arg-type]
                )
            )
        )
        assert result["error"]["code"] == "invalid_arguments"
        assert not list((tmp_path / "var" / "scheduler").glob("*.json"))
    finally:
        store.close()


def test_custom_tool_executor_factory_is_not_wrapped(tmp_path: Path) -> None:
    sentinel = CallableToolExecutor(lambda _call: None)  # type: ignore[arg-type]

    def factory(_hook: object) -> CallableToolExecutor:
        return sentinel

    service, store, _provider = make_service(
        tmp_path,
        [text_script("ok")],
        registry=SkillRegistry.load(BUILTIN_ROOT),
        tool_executor_factory=factory,
    )
    try:
        assert service._make_executor(None) is sentinel  # noqa: SLF001
    finally:
        store.close()


# -- configured-value model-output filter ----------------------------------


def test_model_output_configured_value_is_withheld_from_storage_share_and_replay(
    tmp_path: Path,
) -> None:
    secret = "SYNTHETIC-CHAT-FILTER-VALUE-0001"
    scripts = [
        [
            TextDelta("visible "),
            TextDelta(secret),
            TextDelta(" trailing"),
            UsageReport(10, 5, 15),
            StreamEnd("stop"),
        ],
        text_script("follow up"),
    ]
    service, store, provider = make_service(
        tmp_path, scripts, secrets={"SYNTHETIC_KEY": secret}
    )
    try:
        thread = service.create_thread()

        async def scenario() -> tuple[dict[str, Any], dict[str, Any]]:
            first = await send_and_wait(
                service, thread["id"], "hello", client_turn_id="ct-filter-1"
            )
            second = await send_and_wait(
                service, thread["id"], "again", client_turn_id="ct-filter-2"
            )
            return first, second

        first, second = asyncio.run(scenario())

        events = store.events_after(thread["id"])
        assert secret not in json.dumps(events)
        error = next(event for event in events if event["type"] == "error")
        assert error["code"] == "provider_error"
        assert error["retryable"] is False
        assert store.get_turn(first["turn_id"])["reason"] == "error"
        assert store.get_turn(second["turn_id"])["reason"] == "stop"

        assistant = store.get_message(first["assistant_message_id"])
        assert assistant["blocks"] == [{"type": "text", "text": "visible "}]
        assert assistant["status"] == "error"
        assert secret not in json.dumps(assistant)

        messages, _ = store.list_messages(thread["id"])
        assert secret not in json.dumps(messages)
        snapshot = cards.share_snapshot(
            store.get_thread(thread["id"]), messages, 0
        )
        assert secret not in json.dumps(snapshot)

        assert len(provider.requests) == 2
        for request in provider.requests:
            assert secret not in json.dumps(request.messages)
        # The failed pair is never replayed into the next turn's request.
        assert provider.requests[1].messages == [{"role": "user", "content": "again"}]
    finally:
        store.close()


def test_configured_value_carry_survives_a_tool_step_without_being_stored(
    tmp_path: Path,
) -> None:
    secret = "SYNTHETIC-CHAT-FILTER-VALUE-0001"
    prefix = secret[:6]
    calls: list[Any] = []

    async def executor(call: Any) -> dict[str, Any]:
        calls.append(call)
        return {"ok": True, "output": {"echo": "ok"}}

    scripts = [
        [
            TextDelta(f"answer {prefix}"),
            ToolCallReady(
                index=0, call_id="call_1", name="stub.tool", arguments={"n": 1}
            ),
            UsageReport(10, 5, 15),
            StreamEnd("tool_calls"),
        ],
        [TextDelta(secret[len(prefix) :] + " trailing")],
    ]
    service, store, provider = make_service(
        tmp_path,
        scripts,
        secrets={"SYNTHETIC_KEY": secret},
        tool_executor_factory=executor_factory(executor),
    )
    try:
        thread = service.create_thread()

        async def scenario() -> dict[str, Any]:
            return await send_and_wait(
                service, thread["id"], "hello", client_turn_id="ct-filter-tool"
            )

        payload = asyncio.run(scenario())

        assert len(calls) == 1
        assert store.get_turn(payload["turn_id"])["reason"] == "error"
        assistant = store.get_message(payload["assistant_message_id"])
        assert [block["type"] for block in assistant["blocks"]] == [
            "text",
            "tool_call",
        ]
        assert assistant["blocks"][0]["text"] == "answer "
        events = store.events_after(thread["id"])
        assert secret not in json.dumps(events)
        assert prefix not in json.dumps(events)
        assert len(provider.requests) == 2
        continuation = json.dumps(provider.requests[1].messages)
        assert secret not in continuation
        assert prefix not in continuation
    finally:
        store.close()


@pytest.mark.parametrize(
    ("owner_head", "reply"),
    [
        ("a", f"synthetic-rust-local-text-9f3{REDACTION_MARKER}"),
        ("3a", f"synthetic-rust-local-text-9f{REDACTION_MARKER}"),
        ("9f3a", f"synthetic-rust-local-text-{REDACTION_MARKER}"),
        ("b", "synthetic-rust-local-text-9f3a"),
    ],
    ids=["a", "3a", "9f3a", "no-carry"],
)
def test_withheld_value_prefix_is_marked_in_stream_storage_and_replay(
    tmp_path: Path, owner_head: str, reply: str
) -> None:
    # Local passes its per-launch owner/CSRF/session hex values as scrub
    # values; fixed stand-ins make the withheld prefix deterministic.
    scrub = ((owner_head + "0" * 64)[:64], "5" * 32, "7" * 64)
    scripts = [
        [
            TextDelta("synthetic-rust-local-"),
            TextDelta("text-9f3a"),
            UsageReport(10, 5, 15),
            StreamEnd("stop"),
        ],
        text_script("follow up"),
    ]
    service, store, provider = make_service(tmp_path, scripts, scrub_values=scrub)
    try:
        thread = service.create_thread()

        async def scenario() -> dict[str, Any]:
            first = await send_and_wait(
                service, thread["id"], "hello", client_turn_id="ct-marker-1"
            )
            await send_and_wait(
                service, thread["id"], "again", client_turn_id="ct-marker-2"
            )
            return first

        first = asyncio.run(scenario())

        assert store.get_turn(first["turn_id"])["reason"] == "stop"
        assistant = store.get_message(first["assistant_message_id"])
        assert assistant["blocks"] == [{"type": "text", "text": reply}]
        events = store.events_after(thread["id"])
        streamed = "".join(
            event["text"]
            for event in events
            if event["type"] == "token_delta"
            and event["turn_id"] == first["turn_id"]
        )
        assert streamed == reply
        dumped = json.dumps(events)
        for value in scrub:
            assert value not in dumped
        # The marked reply is ordinary history for the next request.
        assert provider.requests[1].messages == [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": reply},
            {"role": "user", "content": "again"},
        ]
    finally:
        store.close()


def test_unsupported_configured_values_refuse_before_provider_or_text(
    tmp_path: Path,
) -> None:
    oversized = "x" * 5000
    service, store, provider = make_service(
        tmp_path, [text_script("never")], secrets={"HUGE_KEY": oversized}
    )
    try:
        thread = service.create_thread()

        async def scenario() -> dict[str, Any]:
            return await send_and_wait(
                service, thread["id"], "hello", client_turn_id="ct-filter-config"
            )

        payload = asyncio.run(scenario())

        assert provider.requests == []
        events = store.events_after(thread["id"])
        error = next(event for event in events if event["type"] == "error")
        assert error["code"] == "provider_error"
        assert error["retryable"] is False
        assert store.get_turn(payload["turn_id"])["reason"] == "error"
        assistant = store.get_message(payload["assistant_message_id"])
        assert assistant["blocks"] == []
        assert oversized not in json.dumps(events)
    finally:
        store.close()
