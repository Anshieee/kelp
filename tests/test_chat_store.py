"""Durable chat store (KEL-8 §13)."""

from __future__ import annotations

import hashlib
import json
import sqlite3
import threading
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Sequence

import pytest

from chat.store import ChatStore, SkillApprovalExecution, new_id
from openshell.audit import AuditLog


class Clock:
    def __init__(self) -> None:
        self.value = datetime(2026, 10, 29, 9, 0, 0, tzinfo=timezone.utc)

    def __call__(self) -> datetime:
        self.value += timedelta(milliseconds=10)
        return self.value


def make_store(tmp_path: Path) -> tuple[ChatStore, Clock]:
    clock = Clock()
    return ChatStore(tmp_path / "chat.db", now=clock), clock


def test_thread_crud_and_soft_delete(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        assert thread["id"].startswith("ses_")
        assert thread["title"] == "New chat"
        assert thread["title_source"] == "auto"
        assert thread["active_turn_id"] is None

        renamed = store.rename_thread(thread["id"], "GPU cloud pricing")
        assert renamed["title"] == "GPU cloud pricing"
        assert renamed["title_source"] == "user"

        assert store.set_auto_title(thread["id"], "ignored") is False
        assert store.get_thread(thread["id"])["title"] == "GPU cloud pricing"

        assert store.soft_delete_thread(thread["id"]) is True
        assert store.get_thread(thread["id"]) is None
        assert store.list_threads()[0] == []
        assert store.soft_delete_thread(thread["id"]) is False
    finally:
        store.close()


def test_events_are_gap_free_per_thread_and_replayable(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        a = store.create_thread()
        b = store.create_thread()
        for index in range(3):
            store.append_event(a["id"], "token_delta", {"text": str(index)})
        store.append_event(b["id"], "token_delta", {"text": "b"})
        store.append_event(b["id"], "token_delta", {"text": "b2"})

        assert store.last_seq(a["id"]) == 3
        assert store.last_seq(b["id"]) == 2
        replayed = store.events_after(a["id"], 1)
        assert [event["seq"] for event in replayed] == [2, 3]
        assert [event["text"] for event in replayed] == ["1", "2"]
        assert all(event["thread_id"] == a["id"] for event in replayed)
        assert all(event["type"] == "token_delta" for event in replayed)
        assert replayed[0]["ts"].endswith("Z")
    finally:
        store.close()


SPOOFED_BODY = {
    "seq": 999,
    "type": "spoof",
    "thread_id": "other",
    "ts": "x",
    "k": 1,
}


def test_append_event_reserved_keys_cannot_be_overridden_by_payload(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()

        event = store.append_event(thread["id"], "token_delta", dict(SPOOFED_BODY))

        assert event["seq"] == 1
        assert event["type"] == "token_delta"
        assert event["thread_id"] == thread["id"]
        assert event["ts"] != "x"
        assert event["ts"].endswith("Z")
        assert event["k"] == 1
    finally:
        store.close()


def test_events_after_reserved_keys_cannot_be_overridden_by_payload(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        appended = store.append_event(thread["id"], "token_delta", dict(SPOOFED_BODY))

        (replayed,) = store.events_after(thread["id"])

        assert replayed["seq"] == 1
        assert replayed["type"] == "token_delta"
        assert replayed["thread_id"] == thread["id"]
        assert replayed["ts"] == appended["ts"]
        assert replayed["k"] == 1
        assert replayed == appended
    finally:
        store.close()


def test_reserved_payload_keys_are_still_stored_verbatim(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        store.append_event(thread["id"], "token_delta", dict(SPOOFED_BODY))

        row = store._conn.execute(
            "SELECT payload_json FROM events WHERE thread_id = ?", (thread["id"],)
        ).fetchone()

        assert json.loads(row["payload_json"]) == SPOOFED_BODY
    finally:
        store.close()


def test_messages_keep_block_order_and_sources(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        message = store.create_message(
            thread_id=thread["id"],
            turn_id="turn_1",
            role="assistant",
            status="streaming",
            blocks=[
                {"type": "text", "text": "first"},
                {"type": "tool_call", "call_id": "call_1"},
            ],
        )
        store.update_message(
            message["id"],
            status="complete",
            blocks=[
                {"type": "tool_call", "call_id": "call_1"},
                {"type": "text", "text": "second"},
            ],
            sources=[{"id": "src_0", "kind": "web", "url": "https://e.example"}],
            sources_total=3,
        )
        loaded = store.get_message(message["id"])
        assert loaded["status"] == "complete"
        assert [block["type"] for block in loaded["blocks"]] == ["tool_call", "text"]
        assert loaded["blocks"][1]["text"] == "second"
        assert loaded["sources"][0]["url"] == "https://e.example"
        assert loaded["sources_total"] == 3
    finally:
        store.close()


def test_message_pagination_is_oldest_first_with_has_more(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        ids = []
        for index in range(3):
            message = store.create_message(
                thread_id=thread["id"],
                turn_id=f"turn_{index}",
                role="user",
                status="complete",
                blocks=[{"type": "text", "text": f"m{index}"}],
            )
            ids.append(message["id"])
        page, has_more = store.list_messages(thread["id"], limit=2)
        assert has_more is True
        assert [message["id"] for message in page] == ids[1:]
        older, has_more = store.list_messages(thread["id"], limit=2, before=ids[1])
        assert has_more is False
        assert [message["id"] for message in older] == [ids[0]]
    finally:
        store.close()


def test_turns_are_unique_per_client_id_and_latest_wins(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        first = store.create_turn(
            thread_id=thread["id"],
            user_message_id="msg_1",
            assistant_message_id="msg_2",
            client_turn_id="ct-one",
            budget={"max_steps": 6},
        )
        second = store.create_turn(
            thread_id=thread["id"],
            user_message_id="msg_3",
            assistant_message_id="msg_4",
            client_turn_id="ct-two",
            budget={"max_steps": 6},
        )
        assert store.find_turn_by_client_id(thread["id"], "ct-one")["id"] == first["id"]
        assert store.find_turn_by_client_id(thread["id"], "ct-missing") is None
        assert store.latest_turn(thread["id"])["id"] == second["id"]

        store.update_turn(first["id"], state="finished", reason="stop")
        store.update_turn(second["id"], state="finished", reason="stop")
        assert store.running_turns() == []
        assert store.get_turn(first["id"])["reason"] == "stop"
    finally:
        store.close()


def test_approvals_roundtrip_and_status_updates(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        card = {
            "id": "apr_1",
            "thread_id": thread["id"],
            "turn_id": "turn_1",
            "call_id": "call_1",
            "source": "skill",
            "status": "pending",
            "requested_at": "2026-10-29T09:00:00Z",
            "expires_at": "2026-10-29T09:10:00Z",
            "effects": ["write"],
        }
        store.save_approval(card)
        assert store.get_approval("apr_1")["status"] == "pending"
        assert store.list_approvals(status="pending")[0]["id"] == "apr_1"

        store.set_approval_status("apr_1", "approved", decided_at="2026-10-29T09:01:00Z")
        approved = store.get_approval("apr_1")
        assert approved["status"] == "approved"
        assert approved["decided_at"] == "2026-10-29T09:01:00Z"
        assert store.list_approvals(status="pending") == []

        store.set_approval_status("apr_1", "consumed", consumed_at="2026-10-29T09:02:00Z")
        consumed = store.get_approval("apr_1")
        assert consumed["status"] == "consumed"
        assert consumed["consumed_at"] == "2026-10-29T09:02:00Z"
        assert consumed["decided_at"] == "2026-10-29T09:01:00Z"
    finally:
        store.close()


def test_approval_transitions_are_guarded_and_never_reopen(
    tmp_path: Path,
) -> None:
    """A settled approval is terminal; a stale writer cannot revive it."""

    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        card = {
            "id": "apr_guard",
            "thread_id": thread["id"],
            "turn_id": None,
            "call_id": None,
            "source": "skill",
            "status": "pending",
            "requested_at": "2026-10-29T09:00:00Z",
            "expires_at": "2026-10-29T09:10:00Z",
            "effects": ["write"],
        }
        store.save_approval(card)

        approved = store.transition_approval(
            "apr_guard", "approved", allowed_from=("pending",)
        )
        assert approved is not None
        assert approved["status"] == "approved"
        # The second caller of the same transition loses the guard.
        assert (
            store.transition_approval(
                "apr_guard", "denied", allowed_from=("pending",)
            )
            is None
        )
        # Re-saving the original pending card must not undo the decision.
        store.save_approval(dict(card))
        assert store.get_approval("apr_guard")["status"] == "approved"

        consumed = store.transition_approval(
            "apr_guard", "consumed", allowed_from=("approved",)
        )
        assert consumed is not None
        assert consumed["status"] == "consumed"
        # And a late approve/expire cannot move a consumed row either way.
        assert (
            store.transition_approval(
                "apr_guard", "expired", allowed_from=("pending", "approved")
            )
            is None
        )
        store.save_approval({**card, "status": "approved"})
        assert store.get_approval("apr_guard")["status"] == "consumed"
        assert store.transition_approval("apr_missing", "approved") is None
    finally:
        store.close()


@pytest.mark.parametrize(("expiry", "expected_status"), [
    ("2026-10-29T08:00:00.123457-01:00", "consumed"),  # one microsecond left
    ("2026-10-29T10:00:00.123456+01:00", "expired"),   # same instant
    ("2026-10-29T10:00:00.123455+01:00", "expired"),   # one microsecond late
    ("not-a-timestamp", None),
])
def test_skill_execution_uses_authoritative_expiry_column(
    tmp_path: Path, expiry: str, expected_status: str | None,
) -> None:
    now = datetime(2026, 10, 29, 9, 0, 0, 123456, tzinfo=timezone.utc)
    stamp = "2026-10-29T09:00:00.123456Z"
    with ChatStore(tmp_path / "chat.db") as store:
        card = {
            "id": "apr_expiry",
            "thread_id": store.create_thread()["id"],
            "turn_id": "turn_expected",
            "tool": "schedule.create",
            "status": "approved",
            "decided_at": "2026-10-29T08:59:00Z",
            "arguments_digest": "digest_expected",
            "expires_at": expiry,
        }
        store.save_approval(card)
        # Payload refresh cannot grant or revoke time independently of the column.
        store.save_approval({
            **card, "expires_at": (
                "2026-10-28T00:00:00Z" if expected_status == "consumed" else "2099-01-01T00:00:00Z"
            ),
        })

        def execution_clock() -> datetime:
            assert store._conn.in_transaction
            return now

        result = store.transition_approval(
            card["id"], "consumed", allowed_from=("approved",),
            skill_execution=SkillApprovalExecution(
                turn_id="turn_expected", tool="schedule.create",
                arguments_digest="digest_expected", now=execution_clock,
            ),
        )
        if expected_status is None:
            assert result is None
            assert store.get_approval(card["id"])["status"] == "approved"
        else:
            assert result is not None
            assert result["status"] == expected_status
            assert result["consumed_at"] == (stamp if expected_status == "consumed" else None)
            assert result["decided_at"] == (
                stamp if expected_status == "expired" else card["decided_at"]
            )


@pytest.mark.parametrize("guard", ["tenant", "status", "turn", "tool", "digest", "source"])
def test_skill_execution_guard_misses_are_not_expiration(tmp_path: Path, guard: str) -> None:
    with ChatStore(tmp_path / "chat.db") as store:
        status = "pending" if guard == "status" else "approved"
        card = {
            "id": "apr_guarded_expiry",
            "thread_id": store.create_thread()["id"],
            "turn_id": "turn_expected",
            "tool": "schedule.create",
            "status": status,
            "source": "openshell" if guard == "source" else "skill",
            "arguments_digest": "digest_expected",
            "expires_at": "2026-10-29T09:00:00Z",
        }
        store.save_approval(card)
        # A refreshed display payload cannot change these authority columns.
        if guard == "source":
            store.save_approval({**card, "source": "skill"})
        elif guard == "turn":
            store.save_approval({**card, "turn_id": "turn_other"})

        def unexpected_clock() -> datetime:
            pytest.fail("an unauthorized approval should not reach the expiry check")

        result = store.transition_approval(
            card["id"], "consumed", allowed_from=("approved",),
            tenant_id="other" if guard == "tenant" else "owner",
            skill_execution=SkillApprovalExecution(
                turn_id="turn_other" if guard == "turn" else "turn_expected",
                tool="other.tool" if guard == "tool" else "schedule.create",
                arguments_digest="other_digest" if guard == "digest" else "digest_expected",
                now=unexpected_clock,
            ),
        )
        assert result is None
        assert store.get_approval(card["id"])["status"] == status


def test_concurrent_approval_transitions_have_one_winner(tmp_path: Path) -> None:
    """The SQL guard, not a Python compare-and-set, picks the winner."""

    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        for round_index in range(20):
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
            wins: list[str | None] = []

            def worker(status: str) -> None:
                barrier.wait()
                result = store.transition_approval(
                    approval_id, status, allowed_from=("pending",)
                )
                wins.append(status if result is not None else None)

            threads = [
                threading.Thread(target=worker, args=("approved",)),
                threading.Thread(target=worker, args=("denied",)),
            ]
            for item in threads:
                item.start()
            barrier.wait()
            for item in threads:
                item.join()
            winners = [win for win in wins if win is not None]
            assert len(winners) == 1
            assert store.get_approval(approval_id)["status"] == winners[0]
    finally:
        store.close()


def test_artifact_binding_is_write_once(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        owner = store.create_thread()
        other = store.create_thread()
        meta = store.create_artifact(
            {
                "handle": "artifact:q3report01",
                "thread_id": None,
                "name": "q3.pdf",
                "kind": "pdf",
                "mime": "application/pdf",
                "size_bytes": 10,
                "sha256": "abc",
                "storage_path": "q3.pdf",
            }
        )
        assert meta["thread_id"] is None
        assert store.bind_artifact("artifact:q3report01", owner["id"]) is True
        assert store.bind_artifact("artifact:q3report01", other["id"]) is False
        assert store.get_artifact("artifact:q3report01")["thread_id"] == owner["id"]
        assert store.bind_artifact("artifact:missing", owner["id"]) is False
    finally:
        store.close()


def test_snapshot_reports_thread_messages_and_last_seq(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        store.create_message(
            thread_id=thread["id"],
            turn_id="turn_1",
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "hi"}],
        )
        store.append_event(thread["id"], "message_created", {"message_id": "msg_1"})
        snapshot_thread, messages, last_seq, has_more = store.snapshot(thread["id"])
        assert snapshot_thread["id"] == thread["id"]
        assert len(messages) == 1
        assert last_seq == 1
        assert has_more is False
        assert store.snapshot("ses_missing") == (None, [], 0, False)
    finally:
        store.close()


def test_snapshot_pins_message_page_and_cursor_across_wal_commit(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    store, _clock = make_store(tmp_path)
    with store, ChatStore(store.path) as writer:
        thread_id = writer.create_thread(tenant_id="acme")["id"]
        old_blocks = [{"type": "text", "text": "old"}]
        new_blocks = [{"type": "text", "text": "old new"}]
        for role, blocks in [("user", []), ("assistant", old_blocks), ("user", [])]:
            message = store.create_message(
                thread_id=thread_id, turn_id="turn_1", role=role,
                status="complete", blocks=blocks,
            )
            if role == "assistant":
                assistant_id = message["id"]
        before = message["id"]
        store.append_event(thread_id, "token_delta", {"text": "old"})
        list_messages = store.list_messages

        def page_then_commit(*args: Any, **kwargs: Any) -> Any:
            page = list_messages(*args, **kwargs)
            # This synchronous cut finishes the second connection's WAL
            # commit after the first connection materializes blocks.
            with writer.transaction():
                writer.append_event(thread_id, "token_delta", {"text": " new"})
                writer.update_message(assistant_id, blocks=new_blocks)
            return page

        assert store._conn.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
        with monkeypatch.context() as patch:
            patch.setattr(store, "list_messages", page_then_commit)
            assert store.snapshot(thread_id, limit=1, before=before) == (
                None, [], 0, False
            )
            thread, messages, seq, more = store.snapshot(
                thread_id, tenant_id="acme", limit=1, before=before,
            )
        assert thread["id"] == thread_id
        assert [(msg["id"], msg["blocks"]) for msg in messages] == [
            (assistant_id, old_blocks)
        ]
        assert (seq, more) == (1, True)
        _, messages, seq, more = store.snapshot(
            thread_id, tenant_id="acme", limit=1, before=before,
        )
        assert [(msg["id"], msg["blocks"]) for msg in messages] == [
            (assistant_id, new_blocks)
        ]
        assert (seq, more) == (2, True)


def test_snapshot_rejects_outer_write_without_ending_it(tmp_path: Path) -> None:
    with ChatStore(tmp_path / "chat.db") as store:
        thread_id = store.create_thread()["id"]
        with store.transaction():
            store.append_event(thread_id, "token_delta", {"text": "uncommitted"})
            with pytest.raises(RuntimeError, match="transaction"):
                store.snapshot(thread_id)
            assert store._conn.in_transaction
            store.append_event(thread_id, "token_delta", {"text": "also pending"})
        assert store.last_seq(thread_id) == 2


def test_snapshot_rejects_reentrant_write_and_cleans_up(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    with ChatStore(tmp_path / "chat.db") as store:
        thread_id = store.create_thread()["id"]
        list_messages = store.list_messages

        def reentrant_write(*args: Any, **kwargs: Any) -> tuple[list[dict], bool]:
            store.append_event(thread_id, "token_delta", {"text": "not allowed"})
            return list_messages(*args, **kwargs)

        with monkeypatch.context() as patch:
            patch.setattr(store, "list_messages", reentrant_write)
            with pytest.raises(RuntimeError, match="transaction"):
                store.snapshot(thread_id)
        assert not store._conn.in_transaction
        assert store.last_seq(thread_id) == 0
        store.append_event(thread_id, "token_delta", {"text": "allowed"})
        assert store.snapshot(thread_id)[2] == 1


def test_before_marker_lookup_waits_for_connection_owner(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    with ChatStore(tmp_path / "chat.db") as store:
        thread_id = store.create_thread()["id"]
        marker = store.create_message(
            thread_id=thread_id, turn_id="turn_1", role="user", status="complete",
        )["id"]
        lock = store._lock
        waiting = threading.Event()
        trace = []
        results = []

        class ObservedLock:
            def __enter__(self) -> None:
                waiting.set()
                lock.acquire()

            def __exit__(self, *_exc: object) -> None:
                lock.release()

        def page() -> None:
            results.append(store.list_messages(thread_id, before=marker))

        monkeypatch.setattr(store, "_lock", ObservedLock())
        store._conn.set_trace_callback(trace.append)
        reader = threading.Thread(target=page, daemon=True)
        try:
            with lock:
                reader.start()
                assert waiting.wait(5)
                assert trace == [], "marker query ran before acquiring the connection lock"
        finally:
            reader.join(5)
        assert not reader.is_alive()
        assert results == [([], False)]


def test_thread_list_record_queries_hold_connection_lock(tmp_path: Path) -> None:
    with ChatStore(tmp_path / "chat.db") as store:
        thread_id = store.create_thread()["id"]
        unlocked = []

        def check_owner(sql: str) -> None:
            if not store._lock._is_owned():
                unlocked.append(sql)

        # sqlite3 ignores exceptions from trace callbacks, so record violations.
        store._conn.set_trace_callback(check_owner)
        threads, cursor = store.list_threads()
        assert [thread["id"] for thread in threads] == [thread_id]
        assert cursor is None
        assert unlocked == []


def test_transaction_rolls_back_failed_commit_and_releases_connection(
    tmp_path: Path,
) -> None:
    with ChatStore(tmp_path / "chat.db") as store:
        thread_id = store.create_thread()["id"]
        store._conn.execute(
            "CREATE TABLE deferred_test (thread_id TEXT REFERENCES threads(id) "
            "DEFERRABLE INITIALLY DEFERRED)"
        )
        with pytest.raises(sqlite3.IntegrityError, match="FOREIGN KEY"):
            with store.transaction():
                store.append_event(thread_id, "token_delta", {"text": "discarded"})
                store._conn.execute("INSERT INTO deferred_test VALUES ('missing')")
        assert not store._conn.in_transaction
        assert store.events_after(thread_id) == []
        assert store.append_event(thread_id, "token_delta", {"text": "saved"})["seq"] == 1


def test_transaction_preserves_sqlite_error_after_automatic_rollback(tmp_path: Path) -> None:
    with ChatStore(tmp_path / "chat.db") as store:
        thread_id = store.create_thread()["id"]
        store._conn.execute(
            "CREATE TRIGGER reject_test BEFORE INSERT ON events WHEN NEW.type = 'reject' "
            "BEGIN SELECT RAISE(ROLLBACK, 'original database failure'); END"
        )
        with pytest.raises(sqlite3.IntegrityError, match="original database failure"):
            with store.transaction():
                store.append_event(thread_id, "token_delta", {"text": "discarded"})
                store.append_event(thread_id, "reject")
        assert not store._conn.in_transaction
        assert store.events_after(thread_id) == []
        assert store.append_event(thread_id, "token_delta", {"text": "saved"})["seq"] == 1


def test_nested_write_rejects_automatically_rolled_back_outer_transaction(
    tmp_path: Path,
) -> None:
    with ChatStore(tmp_path / "chat.db") as store:
        thread_id = store.create_thread()["id"]
        store._conn.execute(
            "CREATE TRIGGER reject_test BEFORE INSERT ON events WHEN NEW.type = 'reject' "
            "BEGIN SELECT RAISE(ROLLBACK, 'original database failure'); END"
        )
        with pytest.raises(sqlite3.IntegrityError, match="original database failure"):
            with store.transaction():
                try:
                    store.append_event(thread_id, "reject")
                except sqlite3.IntegrityError:
                    assert not store._conn.in_transaction
                    statements: list[str] = []
                    store._conn.set_trace_callback(statements.append)
                    try:
                        with pytest.raises(RuntimeError, match="rolled back"):
                            store.append_event(thread_id, "token_delta", {"text": "discarded"})
                    finally:
                        store._conn.set_trace_callback(None)
                    assert statements == []
                    raise
        assert store.events_after(thread_id) == []
        assert store.append_event(thread_id, "token_delta", {"text": "saved"})["seq"] == 1


def test_thread_cursor_pagination(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        for index in range(3):
            thread = store.create_thread(title=f"t{index}", title_source="user")
            store.touch_thread(thread["id"])
        first, cursor = store.list_threads(limit=2)
        assert len(first) == 2
        assert cursor is not None
        second, next_cursor = store.list_threads(limit=2, cursor=cursor)
        assert len(second) == 1
        assert next_cursor is None
        assert {thread["id"] for thread in first + second} == {
            thread["id"] for thread in store.list_threads(limit=10)[0]
        }
    finally:
        store.close()


def test_session_lifecycle_writes_content_free_audit_rows(tmp_path: Path) -> None:
    """KEL-29: mint, revoke, and mass-revoke each leave one audit row.

    Rows carry the actor and the hash prefix only: the raw session id, the
    device label, and any cookie value must never reach the audit trail.
    """

    clock = Clock()
    audit = AuditLog(tmp_path / "audit.jsonl")
    store = ChatStore(tmp_path / "chat.db", now=clock, audit=audit)
    id_hash = hashlib.sha256(b"raw-session-id").hexdigest()
    label = "Owner's secret laptop"
    try:
        store.session_insert(
            id_hash, label, created_at=1.0, last_seen=1.0, expires_at=2.0
        )
        minted = audit.entries(event="session_minted")
        assert len(minted) == 1
        entry = minted[0]
        assert entry["actor"] == "owner"
        assert entry["outcome"] == "created"
        assert entry["extra"] == {
            "credential": "session",
            "id_short": id_hash[:8],
        }
        rendered = json.dumps(entry)
        assert id_hash not in rendered
        assert label not in rendered
        assert "label" not in entry["extra"]

        assert store.session_revoke(id_hash, revoked_at=3.0) is True
        revoked = audit.entries(event="session_revoked")
        assert len(revoked) == 1
        assert revoked[0]["actor"] == "owner"
        assert revoked[0]["outcome"] == "revoked"
        assert revoked[0]["extra"]["id_short"] == id_hash[:8]
        assert label not in json.dumps(revoked[0])

        # Revoking twice is idempotent and writes no second row.
        assert store.session_revoke(id_hash, revoked_at=4.0) is False
        assert len(audit.entries(event="session_revoked")) == 1

        other = hashlib.sha256(b"second-device").hexdigest()
        store.session_insert(
            other, "Phone", created_at=5.0, last_seen=5.0, expires_at=6.0
        )
        count = store.session_revoke_all(revoked_at=7.0)
        assert count == 1
        aggregate = audit.entries(event="sessions_revoked")
        assert len(aggregate) == 1
        assert aggregate[0]["actor"] == "owner"
        assert aggregate[0]["outcome"] == "revoked"
        assert aggregate[0]["extra"] == {"credential": "session", "count": 1}
        assert "id_short" not in aggregate[0]["extra"]
    finally:
        store.close()


def test_session_lifecycle_without_an_audit_sink_still_works(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        id_hash = hashlib.sha256(b"raw-session-id").hexdigest()
        store.session_insert(
            id_hash, "Laptop", created_at=1.0, last_seen=1.0, expires_at=2.0
        )
        assert store.session_revoke(id_hash, revoked_at=3.0) is True
        assert store.session_revoke_all(revoked_at=4.0) == 0
    finally:
        store.close()


# -- share liveness --------------------------------------------------------


def _create_share(
    store: ChatStore,
    thread_id: str,
    token_hash: str,
    *,
    ttl_seconds: float = 60.0,
    tenant_id: str = "owner",
) -> dict:
    return store.share_create(
        token_hash=token_hash,
        thread_id=thread_id,
        snapshot={"messages": []},
        ttl_seconds=ttl_seconds,
        tenant_id=tenant_id,
    )


def test_share_alive_is_the_public_resolution_predicate(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        live_thread = store.create_thread()["id"]
        live_hash = "l" * 64
        _create_share(store, live_thread, live_hash)
        assert store.share_alive(live_hash) is True
        assert store.share_get(live_hash) is not None

        revoked_thread = store.create_thread()["id"]
        revoked_hash = "r" * 64
        _create_share(store, revoked_thread, revoked_hash)
        assert store.share_revoke(revoked_hash) is True
        assert store.share_alive(revoked_hash) is False
        assert store.share_get(revoked_hash) is None
        assert store.share_get_any(revoked_hash) is not None

        expired_thread = store.create_thread()["id"]
        expired_hash = "e" * 64
        _create_share(store, expired_thread, expired_hash, ttl_seconds=0.0)
        assert store.share_alive(expired_hash) is False
        assert store.share_get(expired_hash) is None
        assert store.share_get_any(expired_hash) is not None

        hidden_thread = store.create_thread()["id"]
        hidden_hash = "h" * 64
        _create_share(store, hidden_thread, hidden_hash)
        assert store.soft_delete_thread(hidden_thread) is True
        assert store.share_alive(hidden_hash) is False
        assert store.share_get(hidden_hash) is None
        assert store.share_get_any(hidden_hash) is not None

        purged_thread = store.create_thread()["id"]
        purged_hash = "p" * 64
        _create_share(store, purged_thread, purged_hash)
        assert store.purge_thread(purged_thread, vacuum=False)["shares"] == 1
        assert store.share_alive(purged_hash) is False
        assert store.share_get(purged_hash) is None
        assert store.share_get_any(purged_hash) is None

        assert store.share_alive("u" * 64) is False
        assert store.share_get("u" * 64) is None
    finally:
        store.close()


def test_share_alive_is_scoped_to_the_share_tenant(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        store.create_thread(thread_id="ses_acme", tenant_id="acme")
        token_hash = "a" * 64
        _create_share(store, "ses_acme", token_hash, tenant_id="acme")

        assert store.share_alive(token_hash) is False
        assert store.share_get(token_hash) is None
        assert store.share_alive(token_hash, tenant_id="acme") is True
        assert store.share_get(token_hash, tenant_id="acme") is not None
    finally:
        store.close()


# -- thread liveness -------------------------------------------------------


def test_thread_exists_is_a_live_lookup_without_materialization(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        store.create_thread(thread_id="ses_acme", tenant_id="acme")

        def no_record(self: ChatStore, row: object) -> dict:
            raise AssertionError("thread_exists materialized a thread row")

        monkeypatch.setattr(ChatStore, "_thread_record", no_record)

        assert store.thread_exists(thread["id"]) is True
        assert store.thread_exists("ses_missing") is False
        assert store.thread_exists(thread["id"], tenant_id="acme") is False
        assert store.thread_exists("ses_acme") is False
        assert store.thread_exists("ses_acme", tenant_id="acme") is True

        assert store.soft_delete_thread(thread["id"]) is True
        assert store.thread_exists(thread["id"]) is False
    finally:
        store.close()


def test_share_sweep_does_not_match_a_cross_tenant_parent(tmp_path: Path) -> None:
    """A share row pointing at another tenant's thread is orphaned, not live."""

    store, _clock = make_store(tmp_path)
    try:
        store.create_thread(thread_id="ses_acme", tenant_id="acme")
        token_hash = "m" * 64
        stamp = store.now_iso()
        with store.transaction():
            store._conn.execute(  # noqa: SLF001 - the row under test is the table
                "INSERT INTO shares (token_hash, owner_id, tenant_id, thread_id, "
                "snapshot_json, snapshot_bytes, created_at, expires_at, "
                "revoked_at) VALUES (?, 'owner', 'owner', 'ses_acme', '{}', 2, "
                "?, ?, NULL)",
                (token_hash, stamp, "9999-12-31T23:59:59Z"),
            )

        report = store.share_sweep()

        assert report["shares"] == 1
        assert store.share_get_any(token_hash) is None
    finally:
        store.close()


# -- prompt history --------------------------------------------------------


def _add_pair(
    store: ChatStore,
    thread_id: str,
    *,
    user_text: str,
    assistant_text: str,
    user_blocks: Sequence[dict[str, Any]] | None = None,
    assistant_blocks: Sequence[dict[str, Any]] | None = None,
    reason: str = "stop",
    user_status: str = "complete",
    assistant_status: str = "complete",
    superseded_by: str | None = None,
    finished: bool = True,
) -> dict[str, str]:
    """Persist one turn the way the service does, and return its ids."""

    turn_id = new_id("turn")
    user = store.create_message(
        thread_id=thread_id,
        turn_id=turn_id,
        role="user",
        status=user_status,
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
        status=assistant_status,
        blocks=(
            list(assistant_blocks)
            if assistant_blocks is not None
            else ([{"type": "text", "text": assistant_text}] if assistant_text else [])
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
    if superseded_by is not None:
        store.update_message(assistant["id"], superseded_by=superseded_by)
    if finished:
        store.update_turn(turn_id, state="finished", reason=reason)
    return {
        "turn_id": turn_id,
        "user_id": user["id"],
        "assistant_id": assistant["id"],
    }


def _add_pending_turn(
    store: ChatStore, thread_id: str, text: str = "current question"
) -> dict[str, str]:
    """The turn whose user message anchors a history read."""

    turn_id = new_id("turn")
    user = store.create_message(
        thread_id=thread_id,
        turn_id=turn_id,
        role="user",
        status="pending",
        blocks=[{"type": "text", "text": text}],
    )
    assistant = store.create_message(
        thread_id=thread_id, turn_id=turn_id, role="assistant", status="streaming"
    )
    store.create_turn(
        thread_id=thread_id,
        user_message_id=user["id"],
        assistant_message_id=assistant["id"],
        client_turn_id=None,
        budget={},
        turn_id=turn_id,
    )
    return {"turn_id": turn_id, "user_id": user["id"]}


def _utf8_text(byte_count: int) -> str:
    """Exactly ``byte_count`` UTF-8 bytes, using a three-byte character."""

    head = "世" * (byte_count // 3)
    return head + "a" * (byte_count - len(head.encode("utf-8")))


def test_original_user_reader_scopes_thread_tenant_role_and_turn_binding(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        other = store.create_thread()
        acme = store.create_thread(thread_id="ses_acme_original", tenant_id="acme")
        pair = _add_pair(
            store,
            thread["id"],
            user_text="owner question",
            assistant_text="owner answer",
        )
        second = _add_pair(
            store,
            thread["id"],
            user_text="second question",
            assistant_text="second answer",
        )
        other_pair = _add_pair(
            store,
            other["id"],
            user_text="other thread question",
            assistant_text="other answer",
        )
        acme_pair = _add_pair(
            store,
            acme["id"],
            user_text="other tenant question",
            assistant_text="other answer",
        )

        read = store.get_original_user_message(
            pair["user_id"],
            thread["id"],
            tenant_id="owner",
            turn_id=pair["turn_id"],
        )
        assert read is not None
        assert read["id"] == pair["user_id"]
        assert read["blocks"] == [{"type": "text", "text": "owner question"}]

        # A retry turn legitimately reuses the original user message. The
        # unqualified read succeeds, but the message is not owned by the retry
        # turn itself.
        retry_turn_id = new_id("turn")
        retry_assistant = store.create_message(
            thread_id=thread["id"],
            turn_id=retry_turn_id,
            role="assistant",
            status="streaming",
        )
        store.create_turn(
            thread_id=thread["id"],
            user_message_id=pair["user_id"],
            assistant_message_id=retry_assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id=retry_turn_id,
        )
        assert (
            store.get_original_user_message(
                pair["user_id"], thread["id"], tenant_id="owner"
            )
            is not None
        )
        assert (
            store.get_original_user_message(
                pair["user_id"],
                thread["id"],
                tenant_id="owner",
                turn_id=retry_turn_id,
            )
            is None
        )

        assert (
            store.get_original_user_message(
                pair["user_id"], other["id"], tenant_id="owner"
            )
            is None
        )
        assert (
            store.get_original_user_message(
                pair["user_id"], thread["id"], tenant_id="acme"
            )
            is None
        )
        assert (
            store.get_original_user_message(
                pair["assistant_id"],
                thread["id"],
                tenant_id="owner",
                turn_id=pair["turn_id"],
            )
            is None
        )
        assert (
            store.get_original_user_message(
                pair["user_id"],
                thread["id"],
                tenant_id="owner",
                turn_id=second["turn_id"],
            )
            is None
        )
        assert (
            store.get_original_user_message(
                other_pair["user_id"], thread["id"], tenant_id="owner"
            )
            is None
        )
        assert (
            store.get_original_user_message(
                acme_pair["user_id"], thread["id"], tenant_id="owner"
            )
            is None
        )

        assert store.soft_delete_thread(thread["id"]) is True
        assert (
            store.get_original_user_message(
                pair["user_id"], thread["id"], tenant_id="owner"
            )
            is None
        )
    finally:
        store.close()


def test_original_user_reader_requires_the_owning_turn_to_reference_it(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        other = _add_pair(
            store,
            thread["id"],
            user_text="legitimate question",
            assistant_text="legitimate answer",
        )
        turn_id = new_id("turn")
        orphan = store.create_message(
            thread_id=thread["id"],
            turn_id=turn_id,
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "orphan question"}],
        )
        assistant = store.create_message(
            thread_id=thread["id"],
            turn_id=turn_id,
            role="assistant",
            status="complete",
        )
        # The message's own turn points at a different user message, so the
        # original-user binding fails on both sides and nothing is returned.
        store.create_turn(
            thread_id=thread["id"],
            user_message_id=other["user_id"],
            assistant_message_id=assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id=turn_id,
        )

        assert (
            store.get_original_user_message(
                orphan["id"],
                thread["id"],
                tenant_id="owner",
                turn_id=turn_id,
            )
            is None
        )
        assert (
            store.get_original_user_message(
                other["user_id"],
                thread["id"],
                tenant_id="owner",
                turn_id=turn_id,
            )
            is None
        )
    finally:
        store.close()


def test_original_user_reader_does_not_materialize_out_of_scope_rows(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        other = store.create_thread()
        pair = _add_pair(
            store,
            thread["id"],
            user_text="owner question",
            assistant_text="owner answer",
        )
        second = _add_pair(
            store,
            thread["id"],
            user_text="second question",
            assistant_text="second answer",
        )
        real_message_record = store._message_record  # noqa: SLF001 - spy seam
        materialized: list[str] = []

        def spy(row: sqlite3.Row) -> dict[str, Any]:
            materialized.append(row["id"])
            return real_message_record(row)

        monkeypatch.setattr(store, "_message_record", spy)

        # Wrong thread, wrong tenant, and wrong role all stop in SQL before
        # ``_message_record`` reads any block row.
        assert (
            store.get_original_user_message(
                pair["user_id"], other["id"], tenant_id="owner"
            )
            is None
        )
        assert (
            store.get_original_user_message(
                pair["user_id"], thread["id"], tenant_id="acme"
            )
            is None
        )
        assert (
            store.get_original_user_message(
                pair["assistant_id"], thread["id"], tenant_id="owner"
            )
            is None
        )
        assert (
            store.get_original_user_message(
                pair["user_id"],
                thread["id"],
                tenant_id="owner",
                turn_id=second["turn_id"],
            )
            is None
        )
        assert materialized == []

        read = store.get_original_user_message(
            pair["user_id"], thread["id"], tenant_id="owner"
        )
        assert read is not None
        assert materialized == [pair["user_id"]]
    finally:
        store.close()


def test_history_pairs_returns_the_recent_completed_suffix_oldest_first(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        turns = [
            _add_pair(
                store,
                thread["id"],
                user_text=f"q{index}",
                assistant_text=f"a{index}",
            )
            for index in range(3)
        ]
        anchor = _add_pending_turn(store, thread["id"])

        pairs = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])

        assert pairs is not None
        assert [pair["user_text"] for pair in pairs] == ["q0", "q1", "q2"]
        assert [pair["assistant_text"] for pair in pairs] == ["a0", "a1", "a2"]
        assert [pair["user_message_id"] for pair in pairs] == [
            turn["user_id"] for turn in turns
        ]
        assert [pair["assistant_message_id"] for pair in pairs] == [
            turn["assistant_id"] for turn in turns
        ]
        assert [pair["turn_id"] for pair in pairs] == [
            turn["turn_id"] for turn in turns
        ]
        assert anchor["user_id"] not in [
            pair["user_message_id"] for pair in pairs
        ]
    finally:
        store.close()


def test_history_pairs_requires_a_verified_anchor_in_the_same_scope(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        other = store.create_thread()
        first = _add_pair(store, thread["id"], user_text="q0", assistant_text="a0")
        _add_pair(store, other["id"], user_text="other q", assistant_text="other a")
        anchor = _add_pending_turn(store, thread["id"])

        # The anchor must exist, be a user message, carry a turn, and belong to
        # this tenant's live thread. Anything else resolves no history at all.
        assert store.history_pairs(thread["id"], user_message_id="msg_missing") is None
        assert (
            store.history_pairs(thread["id"], user_message_id=first["assistant_id"])
            is None
        )
        assert (
            store.history_pairs(other["id"], user_message_id=anchor["user_id"])
            is None
        )
        assert (
            store.history_pairs(
                thread["id"], user_message_id=anchor["user_id"], tenant_id="acme"
            )
            is None
        )
        loose = store.create_message(
            thread_id=thread["id"],
            turn_id="turn_loose",
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "no turn"}],
        )
        assert store.history_pairs(thread["id"], user_message_id=loose["id"]) is None

        # The same anchor on the live, correct scope still reads the suffix, so
        # the empty answers above are the anchor check, not an empty thread.
        pairs = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
        assert pairs is not None and len(pairs) == 1

        store.soft_delete_thread(thread["id"])
        assert (
            store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
            is None
        )
    finally:
        store.close()


def test_history_pairs_excludes_failed_superseded_and_in_flight_turns(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        kept = _add_pair(store, thread["id"], user_text="q0", assistant_text="a0")
        for reason in ("error", "cancelled", "interrupted", "budget", "bogus"):
            _add_pair(
                store,
                thread["id"],
                user_text=f"{reason} q",
                assistant_text=f"{reason} a",
                reason=reason,
            )
        _add_pair(
            store,
            thread["id"],
            user_text="superseded q",
            assistant_text="superseded a",
            superseded_by="turn_replacement",
        )
        _add_pair(
            store,
            thread["id"],
            user_text="streaming q",
            assistant_text="streaming a",
            assistant_status="streaming",
        )
        _add_pair(
            store,
            thread["id"],
            user_text="pending q",
            assistant_text="pending a",
            user_status="pending",
        )
        _add_pair(
            store,
            thread["id"],
            user_text="queued q",
            assistant_text="queued a",
            finished=False,
        )
        anchor = _add_pending_turn(store, thread["id"])

        pairs = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])

        assert pairs is not None
        assert [pair["user_message_id"] for pair in pairs] == [kept["user_id"]]
        assert [pair["assistant_text"] for pair in pairs] == ["a0"]
    finally:
        store.close()


def test_history_pairs_orders_equal_timestamps_by_original_user_insertion(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        turns = [
            _add_pair(
                store,
                thread["id"],
                user_text=f"q{index}",
                assistant_text=f"a{index}",
            )
            for index in range(3)
        ]
        anchor = _add_pending_turn(store, thread["id"])
        # A frozen clock writes one timestamp for every row: only the durable
        # per-thread ordinal can order them.
        stamp = "2026-01-01T00:00:00Z"
        store._conn.execute(  # noqa: SLF001 - forcing the tie the test is about
            "UPDATE messages SET created_at = ?", (stamp,)
        )
        store._conn.execute(  # noqa: SLF001
            "UPDATE turns SET created_at = ?", (stamp,)
        )

        pairs = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
        assert pairs is not None
        assert [pair["user_text"] for pair in pairs] == ["q0", "q1", "q2"]

        # Anchoring at the middle question keeps only what came before it,
        # even though every row carries the same timestamp.
        middle = store.history_pairs(
            thread["id"], user_message_id=turns[1]["user_id"]
        )
        assert middle is not None
        assert [pair["user_text"] for pair in middle] == ["q0"]
    finally:
        store.close()


def test_history_pairs_reads_only_exact_text_blocks(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        turn = _add_pair(
            store,
            thread["id"],
            user_text="question",
            assistant_text="unused",
            user_blocks=[
                {
                    "type": "attachment",
                    "handle": "artifact:abcdefgh",
                    "name": "private.pdf",
                },
                {"type": "text", "text": "question"},
            ],
            assistant_blocks=[
                {
                    "type": "tool_call",
                    "call_id": "call_1",
                    "tool": "web.search",
                    "detail": {"arguments": {"query": "TOOL-ARGUMENT"}},
                },
                {"type": "text", "text": "first"},
                {"type": "approval", "id": "apr_1", "title": "APPROVAL-CARD"},
                {"type": "text", "text": "second"},
            ],
        )
        anchor = _add_pending_turn(store, thread["id"])

        pairs = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])

        assert pairs is not None and len(pairs) == 1
        assert pairs[0]["assistant_message_id"] == turn["assistant_id"]
        assert pairs[0]["user_text"] == "question"
        assert pairs[0]["assistant_text"] == "first\n\nsecond"
        assert set(pairs[0]) == {
            "turn_id",
            "user_message_id",
            "assistant_message_id",
            "user_text",
            "assistant_text",
            "seam_text",
        }
        assert pairs[0]["seam_text"] == "questionfirstsecond"
        dumped = json.dumps(pairs)
        assert "TOOL-ARGUMENT" not in dumped
        assert "artifact:" not in dumped
        assert "APPROVAL-CARD" not in dumped
    finally:
        store.close()


def test_history_pairs_bounds_pairs_and_utf8_bytes(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        many = store.create_thread()
        for index in range(12):
            _add_pair(
                store,
                many["id"],
                user_text=f"q{index}",
                assistant_text=f"a{index}",
            )
        anchor = _add_pending_turn(store, many["id"])
        pairs = store.history_pairs(many["id"], user_message_id=anchor["user_id"])
        assert pairs is not None
        assert len(pairs) == 8  # the named pair limit
        assert [pair["user_text"] for pair in pairs] == [
            f"q{index}" for index in range(4, 12)
        ]

        wide = store.create_thread()
        texts = []
        for index in range(8):
            user_text = _utf8_text(2048)
            assistant_text = _utf8_text(2048)
            texts.append((user_text, assistant_text))
            _add_pair(
                store,
                wide["id"],
                user_text=user_text,
                assistant_text=assistant_text,
            )
        wide_anchor = _add_pending_turn(store, wide["id"])
        bounded = store.history_pairs(
            wide["id"], user_message_id=wide_anchor["user_id"]
        )
        assert bounded is not None
        # 8 pairs x 4096 bytes exceed 24 KiB; the newest 6 fit exactly.
        assert len(bounded) == 6
        assert [pair["user_text"] for pair in bounded] == [
            text[0] for text in texts[2:]
        ]
        assert sum(
            len(pair["user_text"].encode("utf-8"))
            + len(pair["assistant_text"].encode("utf-8"))
            for pair in bounded
        ) == 24 * 1024
    finally:
        store.close()


def test_history_pairs_treats_unreadable_pairs_as_a_boundary(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        malformed = store.create_thread()
        _add_pair(store, malformed["id"], user_text="older", assistant_text="older a")
        broken = _add_pair(
            store, malformed["id"], user_text="readable", assistant_text="ignored"
        )
        store._conn.execute(  # noqa: SLF001 - a damaged historical payload
            "UPDATE blocks SET payload_json = '{not json' "
            "WHERE message_id = ? AND kind = 'text'",
            (broken["assistant_id"],),
        )
        broken_anchor = _add_pending_turn(store, malformed["id"])
        assert (
            store.history_pairs(
                malformed["id"], user_message_id=broken_anchor["user_id"]
            )
            == []
        )

        oversized = store.create_thread()
        _add_pair(store, oversized["id"], user_text="older", assistant_text="older a")
        huge = _add_pair(
            store, oversized["id"], user_text="readable", assistant_text="unused"
        )
        store._conn.execute(  # noqa: SLF001 - a payload no reader should materialize
            "UPDATE blocks SET payload_json = ? "
            "WHERE message_id = ? AND kind = 'text'",
            ("t" * (2 * 24 * 1024 + 1), huge["assistant_id"]),
        )
        huge_anchor = _add_pending_turn(store, oversized["id"])
        assert (
            store.history_pairs(
                oversized["id"], user_message_id=huge_anchor["user_id"]
            )
            == []
        )
    finally:
        store.close()


def test_history_pairs_never_submits_a_pair_over_the_budget(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        _add_pair(store, thread["id"], user_text="older", assistant_text="older a")
        _add_pair(
            store,
            thread["id"],
            user_text="too long",
            assistant_text="unused",
            assistant_blocks=[
                # Under the per-block read ceiling, over the 24 KiB pair budget.
                {"type": "text", "text": "y" * 6000} for _index in range(5)
            ],
        )
        anchor = _add_pending_turn(store, thread["id"])

        # The newest pair does not fit and is not truncated; the older pair is
        # not submitted on its own because that would break contiguity.
        assert (
            store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
            == []
        )
    finally:
        store.close()


def test_history_pairs_is_thread_and_tenant_scoped(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        own = store.create_thread()
        sibling = store.create_thread()
        foreign = store.create_thread(tenant_id="acme")
        mine = _add_pair(store, own["id"], user_text="mine q", assistant_text="mine a")
        _add_pair(
            store, sibling["id"], user_text="sibling q", assistant_text="sibling a"
        )
        _add_pair(
            store, foreign["id"], user_text="foreign q", assistant_text="foreign a"
        )
        anchor = _add_pending_turn(store, own["id"])

        pairs = store.history_pairs(own["id"], user_message_id=anchor["user_id"])
        assert pairs is not None
        assert [pair["user_message_id"] for pair in pairs] == [mine["user_id"]]

        assert store.history_pairs(
            own["id"], user_message_id=anchor["user_id"], tenant_id="acme"
        ) is None
        foreign_anchor = _add_pending_turn(store, foreign["id"])
        foreign_pairs = store.history_pairs(
            foreign["id"],
            user_message_id=foreign_anchor["user_id"],
            tenant_id="acme",
        )
        assert foreign_pairs is not None
        assert [pair["user_text"] for pair in foreign_pairs] == ["foreign q"]
        assert store.history_pairs(
            foreign["id"], user_message_id=foreign_anchor["user_id"]
        ) is None
    finally:
        store.close()


def test_history_pairs_reads_without_mutating_the_store(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        for index in range(3):
            _add_pair(
                store,
                thread["id"],
                user_text=f"q{index}",
                assistant_text=f"a{index}",
            )
        anchor = _add_pending_turn(store, thread["id"])

        before_messages = store.list_messages(thread["id"])[0]
        before_turns = [
            store.get_turn(turn["id"])
            for turn in store._conn.execute(  # noqa: SLF001
                "SELECT id FROM turns WHERE thread_id = ?", (thread["id"],)
            ).fetchall()
        ]
        before_events = store.events_after(thread["id"])

        assert store.history_pairs(thread["id"], user_message_id=anchor["user_id"])

        assert store.list_messages(thread["id"])[0] == before_messages
        assert [
            store.get_turn(turn["id"])
            for turn in store._conn.execute(  # noqa: SLF001
                "SELECT id FROM turns WHERE thread_id = ?", (thread["id"],)
            ).fetchall()
        ] == before_turns
        assert store.events_after(thread["id"]) == before_events
    finally:
        store.close()


# -- message order migration ----------------------------------------------

_LEGACY_MESSAGES_SCHEMA = """
CREATE TABLE threads (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    title_source TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT
);
CREATE TABLE messages (
    id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    role TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    superseded_by TEXT,
    sources_json TEXT NOT NULL DEFAULT '[]',
    sources_total INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE events (
    thread_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    ts TEXT NOT NULL,
    PRIMARY KEY (thread_id, seq)
);
"""


def _legacy_messages_database(
    path: Path, published: dict[str, int] | None = None
) -> None:
    """A pre-``thread_seq`` database.

    ``published`` maps a message id to the ``seq`` of its ``message_created``
    event, which is the insertion order the migration must prefer.
    """

    connection = sqlite3.connect(path)
    connection.executescript(_LEGACY_MESSAGES_SCHEMA)
    connection.execute(
        "INSERT INTO threads VALUES "
        "('ses_legacy', 'old chat', 'user', '2026-01-01T00:00:00Z', "
        "'2026-01-01T00:00:00Z', NULL)"
    )
    for index in range(3):
        connection.execute(
            "INSERT INTO messages VALUES (?, 'ses_legacy', 'turn_legacy', 'user', "
            "'complete', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL, "
            "'[]', 0)",
            (f"msg_legacy_{index}",),
        )
    for message_id, seq in (published or {}).items():
        connection.execute(
            "INSERT INTO events VALUES ('ses_legacy', ?, 'message_created', ?, "
            "'2026-01-01T00:00:00Z')",
            (seq, json.dumps({"message": {"id": message_id}})),
        )
    connection.commit()
    connection.close()


def test_message_order_migration_prefers_the_published_event_order(
    tmp_path: Path,
) -> None:
    path = tmp_path / "chat.db"
    # Every row shares one timestamp, and the published order contradicts both
    # the id order and the insertion order of this fixture.
    _legacy_messages_database(
        path,
        published={"msg_legacy_0": 5, "msg_legacy_1": 2, "msg_legacy_2": 9},
    )

    store = ChatStore(path)
    try:
        rows = store._conn.execute(  # noqa: SLF001 - the migrated column under test
            "SELECT id, thread_seq FROM messages ORDER BY thread_seq"
        ).fetchall()
        assert [row["id"] for row in rows] == [
            "msg_legacy_1",
            "msg_legacy_0",
            "msg_legacy_2",
        ]
        assert [row["thread_seq"] for row in rows] == [1, 2, 3]

        # A message written after the migration continues the same counter,
        # so old and new rows share one durable order.
        fresh = store.create_message(
            thread_id="ses_legacy",
            turn_id="turn_new",
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "new"}],
        )
        assert store._conn.execute(  # noqa: SLF001
            "SELECT thread_seq FROM messages WHERE id = ?", (fresh["id"],)
        ).fetchone()[0] == 4
    finally:
        store.close()

    reopened = ChatStore(path)
    try:
        rows = reopened._conn.execute(  # noqa: SLF001
            "SELECT thread_seq FROM messages ORDER BY thread_seq"
        ).fetchall()
        assert [row["thread_seq"] for row in rows] == [1, 2, 3, 4]
    finally:
        reopened.close()


def test_message_order_migration_falls_back_when_no_event_was_published(
    tmp_path: Path,
) -> None:
    path = tmp_path / "chat.db"
    _legacy_messages_database(path)

    store = ChatStore(path)
    try:
        rows = store._conn.execute(  # noqa: SLF001
            "SELECT id, thread_seq FROM messages ORDER BY thread_seq"
        ).fetchall()
        assert [row["id"] for row in rows] == [
            "msg_legacy_0",
            "msg_legacy_1",
            "msg_legacy_2",
        ]
        assert [row["thread_seq"] for row in rows] == [1, 2, 3]
    finally:
        store.close()


def test_message_order_migration_rolls_back_and_leaves_the_old_schema(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    path = tmp_path / "chat.db"
    store = ChatStore(path)
    try:
        thread = store.create_thread()
        store.create_message(
            thread_id=thread["id"],
            turn_id="turn_1",
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "kept"}],
        )
    finally:
        store.close()

    connection = sqlite3.connect(path)
    connection.execute("DROP INDEX IF EXISTS messages_thread_seq")
    # Rebuild `messages` without `thread_seq` instead of `ALTER TABLE ... DROP
    # COLUMN`: some SQLite releases (3.46.1, for one, unlike 3.54.1) fail to
    # rewrite this table's DDL because a comment precedes the column
    # ("error in table messages after drop column: incomplete input").
    legacy_columns = [
        row
        for row in connection.execute("PRAGMA table_info(messages)")
        if row[1] != "thread_seq"
    ]
    definitions = ", ".join(
        " ".join(
            part
            for part in (
                name,
                declared,
                "PRIMARY KEY" if primary_key else "",
                "NOT NULL" if not_null else "",
                f"DEFAULT {default}" if default is not None else "",
            )
            if part
        )
        for _cid, name, declared, not_null, default, primary_key in legacy_columns
    )
    names = ", ".join(row[1] for row in legacy_columns)
    connection.executescript(
        f"""
        CREATE TABLE messages_legacy ({definitions});
        INSERT INTO messages_legacy ({names}) SELECT {names} FROM messages;
        DROP TABLE messages;
        ALTER TABLE messages_legacy RENAME TO messages;
        """
    )
    connection.close()

    original = ChatStore._backfill_message_order

    def boom(self: ChatStore) -> None:
        raise RuntimeError("backfill failed")

    monkeypatch.setattr(ChatStore, "_backfill_message_order", boom)
    with pytest.raises(RuntimeError):
        ChatStore(path)
    monkeypatch.setattr(ChatStore, "_backfill_message_order", original)

    connection = sqlite3.connect(path)
    columns = {
        row[1] for row in connection.execute("PRAGMA table_info(messages)")
    }
    kept = connection.execute("SELECT id, status FROM messages").fetchall()
    connection.close()
    assert "thread_seq" not in columns
    assert len(kept) == 1

    reopened = ChatStore(path)
    try:
        rows = reopened._conn.execute(  # noqa: SLF001
            "SELECT id, thread_seq FROM messages"
        ).fetchall()
        assert [row["thread_seq"] for row in rows] == [1]
    finally:
        reopened.close()


# -- history read bounds and strictness -----------------------------------


def test_history_pairs_rejects_the_pair_when_a_text_block_is_over_the_ceiling(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        _add_pair(store, thread["id"], user_text="older", assistant_text="older a")
        _add_pair(
            store,
            thread["id"],
            user_text="readable",
            assistant_text="unused",
            assistant_blocks=[
                {"type": "text", "text": "sibling"},
                {"type": "text", "text": "y" * (2 * 24 * 1024 + 1)},
            ],
        )
        anchor = _add_pending_turn(store, thread["id"])

        # The oversized block is rejected, but the pair must not be replayed
        # from its readable sibling: that would be a partial message.
        assert (
            store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
            == []
        )
    finally:
        store.close()


def test_history_pairs_treats_undecodable_blocks_as_a_boundary(
    tmp_path: Path,
) -> None:
    """A stored payload that cannot become wire text stops the read."""

    store, _clock = make_store(tmp_path)
    try:
        cases = {
            # Valid JSON whose text is a lone surrogate: not UTF-8 encodable.
            "surrogate": '{"type":"text","text":"\\ud800"}',
            # Valid JSON, but far deeper than any legitimate block.
            "nested": "[" * 22000 + "]" * 22000,
            # Not JSON at all.
            "garbage": "{not json",
            # A stored type that is not text.
            "wrong-type": '{"type":"tool_call","call_id":"call_1"}',
            # A stored type the decoder cannot treat as a block.
            "not-an-object": '"text"',
        }
        for label, payload in cases.items():
            thread = store.create_thread()
            _add_pair(
                store, thread["id"], user_text="older", assistant_text="older a"
            )
            broken = _add_pair(
                store,
                thread["id"],
                user_text="readable",
                assistant_text="unused",
            )
            store._conn.execute(  # noqa: SLF001 - a damaged historical payload
                "UPDATE blocks SET payload_json = ? "
                "WHERE message_id = ? AND kind = 'text'",
                (payload, broken["assistant_id"]),
            )
            # A non-text payload under the text kind is a boundary, and the
            # helper must not raise for any of these shapes.
            anchor = _add_pending_turn(store, thread["id"])
            assert (
                store.history_pairs(
                    thread["id"], user_message_id=anchor["user_id"]
                )
                == []
            ), label

        thread = store.create_thread()
        _add_pair(store, thread["id"], user_text="older", assistant_text="older a")
        blob = _add_pair(
            store, thread["id"], user_text="readable", assistant_text="unused"
        )
        store._conn.execute(  # noqa: SLF001 - a stored BLOB, not JSON text
            "UPDATE blocks SET payload_json = CAST(x'00ff' AS BLOB) "
            "WHERE message_id = ? AND kind = 'text'",
            (blob["assistant_id"],),
        )
        anchor = _add_pending_turn(store, thread["id"])
        assert (
            store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
            == []
        )
    finally:
        store.close()


def test_history_text_block_treats_a_recursion_fault_as_unreadable(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import chat.store as chat_store

    def boom(_payload: Any) -> Any:
        raise RecursionError("too deep")

    monkeypatch.setattr(chat_store.json, "loads", boom)
    assert chat_store._history_text_block('{"type":"text","text":"ok"}') is None


def test_history_pairs_uses_the_newest_assistant_ordinal_for_a_shared_user_message(
    tmp_path: Path,
) -> None:
    """Two turns may claim one user message; the newest assistant wins.

    The ids and timestamps are chosen so any id/created_at tie-break would pick
    the older answer. ``thread_seq`` is the only ordering read.
    """

    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        user = store.create_message(
            thread_id=thread["id"],
            turn_id="turn_zzz",
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "shared question"}],
            message_id="msg_shared",
        )
        old_assistant = store.create_message(
            thread_id=thread["id"],
            turn_id="turn_zzz",
            role="assistant",
            status="complete",
            blocks=[{"type": "text", "text": "old answer"}],
            message_id="msg_zzz_assistant",
        )
        store.create_turn(
            thread_id=thread["id"],
            user_message_id=user["id"],
            assistant_message_id=old_assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id="turn_zzz",
        )
        store.update_turn("turn_zzz", state="finished", reason="stop")
        new_assistant = store.create_message(
            thread_id=thread["id"],
            turn_id="turn_aaa",
            role="assistant",
            status="complete",
            blocks=[{"type": "text", "text": "new answer"}],
            message_id="msg_aaa_assistant",
        )
        store.create_turn(
            thread_id=thread["id"],
            user_message_id=user["id"],
            assistant_message_id=new_assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id="turn_aaa",
        )
        store.update_turn("turn_aaa", state="finished", reason="stop")
        anchor = _add_pending_turn(store, thread["id"])
        store._conn.execute(  # noqa: SLF001 - forcing the tie the test is about
            "UPDATE turns SET created_at = '2026-01-01T00:00:00Z'"
        )
        store._conn.execute(  # noqa: SLF001
            "UPDATE messages SET created_at = '2026-01-01T00:00:00Z'"
        )

        pairs = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
        assert pairs is not None
        assert len(pairs) == 1
        assert pairs[0]["assistant_message_id"] == "msg_aaa_assistant"
        assert pairs[0]["assistant_text"] == "new answer"

        # ``thread_seq`` is column data: a VACUUM that may rewrite rowids must
        # not change the answer.
        assert store.vacuum() is True
        after = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
        assert after is not None and len(after) == 1
        assert after[0]["assistant_text"] == "new answer"
    finally:
        store.close()


def test_history_pairs_requires_turn_identity_and_keeps_a_retry_user_link(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        # A retry copies the original user link onto a new turn: it stays valid.
        retried = store.create_thread()
        user = store.create_message(
            thread_id=retried["id"],
            turn_id="turn_original",
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "failed question"}],
        )
        failed_assistant = store.create_message(
            thread_id=retried["id"],
            turn_id="turn_original",
            role="assistant",
            status="error",
            blocks=[{"type": "text", "text": "failed answer"}],
        )
        store.create_turn(
            thread_id=retried["id"],
            user_message_id=user["id"],
            assistant_message_id=failed_assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id="turn_original",
        )
        store.update_turn("turn_original", state="finished", reason="error")
        retry_assistant = store.create_message(
            thread_id=retried["id"],
            turn_id="turn_retry",
            role="assistant",
            status="complete",
            blocks=[{"type": "text", "text": "recovered answer"}],
        )
        store.create_turn(
            thread_id=retried["id"],
            user_message_id=user["id"],
            assistant_message_id=retry_assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id="turn_retry",
        )
        store.update_turn("turn_retry", state="finished", reason="stop")
        store.update_message(failed_assistant["id"], superseded_by="turn_retry")
        anchor = _add_pending_turn(store, retried["id"])
        pairs = store.history_pairs(
            retried["id"], user_message_id=anchor["user_id"]
        )
        assert pairs is not None and len(pairs) == 1
        assert pairs[0]["assistant_text"] == "recovered answer"
        assert pairs[0]["user_message_id"] == user["id"]

        # An assistant message that does not belong to the turn it is joined to
        # is not a pair.
        broken = store.create_thread()
        turn = _add_pair(store, broken["id"], user_text="q", assistant_text="a")
        store._conn.execute(  # noqa: SLF001 - forged turn identity on the reply
            "UPDATE messages SET turn_id = 'turn_other' WHERE id = ?",
            (turn["assistant_id"],),
        )
        broken_anchor = _add_pending_turn(store, broken["id"])
        assert (
            store.history_pairs(
                broken["id"], user_message_id=broken_anchor["user_id"]
            )
            == []
        )

        # A user message whose own turn was never in this thread is not the
        # source of a pair.
        orphan = store.create_thread()
        orphaned = _add_pair(store, orphan["id"], user_text="q", assistant_text="a")
        store._conn.execute(  # noqa: SLF001 - the original turn link is gone
            "UPDATE messages SET turn_id = 'turn_absent' WHERE id = ?",
            (orphaned["user_id"],),
        )
        orphan_anchor = _add_pending_turn(store, orphan["id"])
        assert (
            store.history_pairs(
                orphan["id"], user_message_id=orphan_anchor["user_id"]
            )
            == []
        )
    finally:
        store.close()


def test_history_pairs_caps_the_candidate_window_before_eligibility(
    tmp_path: Path,
) -> None:
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        for index in range(5):
            _add_pair(
                store,
                thread["id"],
                user_text=f"kept {index}",
                assistant_text=f"kept a{index}",
            )
        for index in range(20):
            _add_pair(
                store,
                thread["id"],
                user_text=f"failed {index}",
                assistant_text=f"failed a{index}",
                reason="error",
            )
        anchor = _add_pending_turn(store, thread["id"])
        pairs = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
        assert pairs is not None
        assert [pair["user_text"] for pair in pairs] == [
            f"kept {index}" for index in range(5)
        ]

        # The search window is bounded: when more than the window's worth of
        # newer user messages are ineligible, older valid pairs are omitted
        # rather than forcing an unbounded scan.
        far = store.create_thread()
        for index in range(8):
            _add_pair(
                store,
                far["id"],
                user_text=f"kept {index}",
                assistant_text=f"kept a{index}",
            )
        for index in range(40):
            _add_pair(
                store,
                far["id"],
                user_text=f"failed {index}",
                assistant_text=f"failed a{index}",
                reason="error",
            )
        far_anchor = _add_pending_turn(store, far["id"])
        assert (
            store.history_pairs(
                far["id"], user_message_id=far_anchor["user_id"]
            )
            == []
        )
    finally:
        store.close()


def test_history_pairs_does_not_truncate_when_the_row_limit_fits_exactly(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import chat.store as chat_store

    monkeypatch.setattr(chat_store, "HISTORY_ROW_LIMIT", 4)
    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        _add_pair(store, thread["id"], user_text="q", assistant_text="a")
        anchor = _add_pending_turn(store, thread["id"])
        # Anchor row + marker + user block + assistant block == the limit.
        pairs = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
        assert pairs is not None and len(pairs) == 1
        assert pairs[0]["user_text"] == "q"
    finally:
        store.close()


def test_history_query_never_returns_oversized_block_bytes(tmp_path: Path) -> None:
    """The read ceiling is applied inside SQLite, not by discarding the row."""

    import chat.store as chat_store

    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        _add_pair(store, thread["id"], user_text="q", assistant_text="unused")
        pair = _add_pair(
            store,
            thread["id"],
            user_text="q2",
            assistant_text="unused",
            assistant_blocks=[
                {"type": "text", "text": "small"},
                {"type": "text", "text": "y" * (2 * 24 * 1024 + 1)},
            ],
        )
        anchor = _add_pending_turn(store, thread["id"])
        rows = store._conn.execute(  # noqa: SLF001 - the bounded read itself
            chat_store._HISTORY_SQL,
            {
                "anchor_id": anchor["user_id"],
                "thread_id": thread["id"],
                "tenant_id": "owner",
                "candidate_limit": chat_store.HISTORY_CANDIDATE_LIMIT,
                "block_bytes": chat_store.HISTORY_BLOCK_BYTES,
                "row_limit_plus_one": chat_store.HISTORY_ROW_LIMIT + 1,
            },
        ).fetchall()
        blocks = [
            row
            for row in rows
            if row["turn_id"] == pair["turn_id"]
            and row["block_index"] is not None
            and row["is_assistant"] == 1
        ]
        assert len(blocks) == 2
        assert blocks[0]["payload_json"] is not None
        assert blocks[0]["rejected"] == 0
        # The oversized row is present as metadata with no payload at all.
        assert blocks[1]["payload_json"] is None
        assert blocks[1]["rejected"] == 1
    finally:
        store.close()


def test_history_pairs_requires_the_anchors_original_turn(tmp_path: Path) -> None:
    store, _clock = make_store(tmp_path)
    try:
        # A legitimate retry anchor: the user row still points at the original
        # turn, so the retried turn is a usable anchor (no prior pairs).
        retried = store.create_thread()
        user = store.create_message(
            thread_id=retried["id"],
            turn_id="turn_original",
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "failed question"}],
        )
        failed_assistant = store.create_message(
            thread_id=retried["id"],
            turn_id="turn_original",
            role="assistant",
            status="error",
        )
        store.create_turn(
            thread_id=retried["id"],
            user_message_id=user["id"],
            assistant_message_id=failed_assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id="turn_original",
        )
        store.update_turn("turn_original", state="finished", reason="error")
        retry_assistant = store.create_message(
            thread_id=retried["id"],
            turn_id="turn_retry",
            role="assistant",
            status="streaming",
        )
        store.create_turn(
            thread_id=retried["id"],
            user_message_id=user["id"],
            assistant_message_id=retry_assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id="turn_retry",
        )
        store.update_turn("turn_retry", state="running")
        assert (
            store.history_pairs(retried["id"], user_message_id=user["id"]) == []
        )

        # A forged anchor whose own turn lives in another thread is unusable.
        thread = store.create_thread()
        other = store.create_thread()
        pair = _add_pair(store, thread["id"], user_text="q", assistant_text="a")
        store._conn.execute(  # noqa: SLF001 - dangling original turn link
            "UPDATE messages SET turn_id = 'turn_absent' WHERE id = ?",
            (pair["user_id"],),
        )
        assert (
            store.history_pairs(thread["id"], user_message_id=pair["user_id"])
            is None
        )
        assert (
            store.history_pairs(other["id"], user_message_id=pair["user_id"])
            is None
        )
    finally:
        store.close()


# -- history: ordinal integrity and typed storage -------------------------


def test_history_pairs_rejects_a_null_assistant_ordinal(tmp_path: Path) -> None:
    """A mixed-version downgrade can leave an assistant without an ordinal."""

    import chat.store as chat_store

    store, _clock = make_store(tmp_path)
    try:
        # Sole turn: the NULL-ordinal assistant must not be replayed at all.
        alone = store.create_thread()
        only = _add_pair(store, alone["id"], user_text="q", assistant_text="a")
        store._conn.execute(  # noqa: SLF001 - a downgraded writer's row
            "UPDATE messages SET thread_seq = NULL WHERE id = ?",
            (only["assistant_id"],),
        )
        assert store.history_pairs(alone["id"], user_message_id=only["user_id"]) == []

        # A good same-user retry exists: the retry is authoritative, and the
        # NULL-ordinal answer is never a pair beside it.
        retried = store.create_thread()
        user = store.create_message(
            thread_id=retried["id"],
            turn_id="turn_null",
            role="user",
            status="complete",
            blocks=[{"type": "text", "text": "question"}],
        )
        null_assistant = store.create_message(
            thread_id=retried["id"],
            turn_id="turn_null",
            role="assistant",
            status="complete",
            blocks=[{"type": "text", "text": "unknown chronology"}],
        )
        store.create_turn(
            thread_id=retried["id"],
            user_message_id=user["id"],
            assistant_message_id=null_assistant["id"],
            client_turn_id=None,
            budget={},
            turn_id="turn_null",
        )
        store.update_turn("turn_null", state="finished", reason="stop")
        good = store.create_message(
            thread_id=retried["id"],
            turn_id="turn_good",
            role="assistant",
            status="complete",
            blocks=[{"type": "text", "text": "latest answer"}],
        )
        store.create_turn(
            thread_id=retried["id"],
            user_message_id=user["id"],
            assistant_message_id=good["id"],
            client_turn_id=None,
            budget={},
            turn_id="turn_good",
        )
        store.update_turn("turn_good", state="finished", reason="stop")
        store._conn.execute(  # noqa: SLF001 - a downgraded writer's row
            "UPDATE messages SET thread_seq = NULL WHERE id = ?",
            (null_assistant["id"],),
        )
        anchor = _add_pending_turn(store, retried["id"])

        pairs = store.history_pairs(
            retried["id"], user_message_id=anchor["user_id"]
        )
        assert pairs is not None
        assert [pair["assistant_message_id"] for pair in pairs] == [good["id"]]
        assert [pair["assistant_text"] for pair in pairs] == ["latest answer"]

        rows = store._conn.execute(  # noqa: SLF001 - the bounded read itself
            chat_store._HISTORY_SQL,
            {
                "anchor_id": anchor["user_id"],
                "thread_id": retried["id"],
                "tenant_id": "owner",
                "candidate_limit": chat_store.HISTORY_CANDIDATE_LIMIT,
                "block_bytes": chat_store.HISTORY_BLOCK_BYTES,
                "row_limit_plus_one": chat_store.HISTORY_ROW_LIMIT + 1,
            },
        ).fetchall()
        assert null_assistant["id"] not in {
            row["assistant_message_id"] for row in rows
        }
    finally:
        store.close()


def test_history_pairs_rejects_assistant_ordinals_outside_their_turn(
    tmp_path: Path,
) -> None:
    """An answer must be after its own question and before the anchor."""

    store, _clock = make_store(tmp_path)
    try:
        # (a) not strictly after the user message of the same pair.
        same = store.create_thread()
        pair = _add_pair(store, same["id"], user_text="q", assistant_text="a")
        user_seq = store._conn.execute(  # noqa: SLF001
            "SELECT thread_seq FROM messages WHERE id = ?", (pair["user_id"],)
        ).fetchone()[0]
        store._conn.execute(  # noqa: SLF001 - assistant not after its user
            "UPDATE messages SET thread_seq = ? WHERE id = ?",
            (user_seq, pair["assistant_id"]),
        )
        assert (
            store.history_pairs(same["id"], user_message_id=pair["user_id"]) == []
        )

        # (b) at the anchor's ordinal, and (c) beyond it: a future answer.
        for bump in (0, 1):
            thread = store.create_thread()
            seeded = _add_pair(
                store, thread["id"], user_text="q", assistant_text="a"
            )
            anchor = _add_pending_turn(store, thread["id"])
            anchor_seq = store._conn.execute(  # noqa: SLF001
                "SELECT thread_seq FROM messages WHERE id = ?",
                (anchor["user_id"],),
            ).fetchone()[0]
            store._conn.execute(  # noqa: SLF001 - assistant at/after the anchor
                "UPDATE messages SET thread_seq = ? WHERE id = ?",
                (anchor_seq + bump, seeded["assistant_id"]),
            )
            assert (
                store.history_pairs(
                    thread["id"], user_message_id=anchor["user_id"]
                )
                == []
            )
    finally:
        store.close()


def test_history_pairs_fails_closed_on_duplicate_user_ordinals(
    tmp_path: Path,
) -> None:
    """Damaged duplicate ordinals cannot merge two turns into one pair."""

    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        first = _add_pair(store, thread["id"], user_text="q_a", assistant_text="a_a")
        second = _add_pair(store, thread["id"], user_text="q_b", assistant_text="a_b")
        third = _add_pair(store, thread["id"], user_text="q_c", assistant_text="a_c")
        first_seq = store._conn.execute(  # noqa: SLF001
            "SELECT thread_seq FROM messages WHERE id = ?", (first["user_id"],)
        ).fetchone()[0]
        # Push the *later* pair down onto the earlier pair's ordinal so both
        # pairs stay internally consistent (assistant after its own user) and
        # only the duplicate ordinal is damaged.
        store._conn.execute(  # noqa: SLF001 - two user rows on one ordinal
            "UPDATE messages SET thread_seq = ? WHERE id = ?",
            (first_seq, second["user_id"]),
        )
        anchor = _add_pending_turn(store, thread["id"])

        pairs = store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
        assert pairs is not None
        # Only the newer pair with a unique ordinal survives; the duplicated
        # ordinal and everything older are a boundary.
        assert [(pair["user_text"], pair["assistant_text"]) for pair in pairs] == [
            ("q_c", "a_c")
        ]
        assert [pair["user_message_id"] for pair in pairs] == [third["user_id"]]

        # A duplicate at the newest ordinal leaves no history at all.
        newest_dup = store.create_thread()
        older = _add_pair(
            store, newest_dup["id"], user_text="q_x", assistant_text="a_x"
        )
        newest = _add_pair(
            store, newest_dup["id"], user_text="q_y", assistant_text="a_y"
        )
        older_seq = store._conn.execute(  # noqa: SLF001
            "SELECT thread_seq FROM messages WHERE id = ?", (older["user_id"],)
        ).fetchone()[0]
        store._conn.execute(  # noqa: SLF001
            "UPDATE messages SET thread_seq = ? WHERE id = ?",
            (older_seq, newest["user_id"]),
        )
        dup_anchor = _add_pending_turn(store, newest_dup["id"])
        assert (
            store.history_pairs(
                newest_dup["id"], user_message_id=dup_anchor["user_id"]
            )
            == []
        )
    finally:
        store.close()


def test_history_pairs_rejects_valid_json_stored_as_a_blob(tmp_path: Path) -> None:
    """The text boundary is the stored type, not whether the bytes parse."""

    import chat.store as chat_store

    store, _clock = make_store(tmp_path)
    try:
        thread = store.create_thread()
        pair = _add_pair(store, thread["id"], user_text="q", assistant_text="unused")
        store._conn.execute(  # noqa: SLF001 - valid JSON, wrong storage class
            "UPDATE blocks SET payload_json = CAST(? AS BLOB) "
            "WHERE message_id = ? AND kind = 'text'",
            (b'{"type":"text","text":"blob text"}', pair["assistant_id"]),
        )
        stored = store._conn.execute(  # noqa: SLF001
            "SELECT typeof(payload_json) AS kind FROM blocks "
            "WHERE message_id = ? AND kind = 'text'",
            (pair["assistant_id"],),
        ).fetchone()["kind"]
        assert stored == "blob"

        anchor = _add_pending_turn(store, thread["id"])
        assert (
            store.history_pairs(thread["id"], user_message_id=anchor["user_id"])
            == []
        )

        rows = store._conn.execute(  # noqa: SLF001 - the bounded read itself
            chat_store._HISTORY_SQL,
            {
                "anchor_id": anchor["user_id"],
                "thread_id": thread["id"],
                "tenant_id": "owner",
                "candidate_limit": chat_store.HISTORY_CANDIDATE_LIMIT,
                "block_bytes": chat_store.HISTORY_BLOCK_BYTES,
                "row_limit_plus_one": chat_store.HISTORY_ROW_LIMIT + 1,
            },
        ).fetchall()
        blocks = [
            row
            for row in rows
            if row["turn_id"] == pair["turn_id"]
            and row["is_assistant"] == 1
            and row["block_index"] is not None
        ]
        assert len(blocks) == 1
        assert blocks[0]["payload_json"] is None
        assert blocks[0]["rejected"] == 1
    finally:
        store.close()
