"""SSE framing, replay, heartbeat, and idle close (KEL-8 §4)."""

from __future__ import annotations

import json
import threading
import time
from pathlib import Path
from typing import Callable

import pytest

from chat.store import ChatStore
from chat.stream import EventBus, format_comment, format_event, sse_frames


def _event(frame: str) -> dict:
    lines = frame.splitlines()
    data = next(line[len("data: ") :] for line in lines if line.startswith("data: "))
    return json.loads(data)


def make_store(tmp_path: Path) -> tuple[ChatStore, EventBus, str]:
    store = ChatStore(tmp_path / "chat.db")
    bus = EventBus()
    thread = store.create_thread()
    return store, bus, thread["id"]


def test_format_event_matches_the_wire_contract() -> None:
    frame = format_event(
        {"seq": 1042, "thread_id": "ses_1", "type": "token_delta", "text": "The current"},
        retry=2000,
    )
    assert frame.startswith("id: 1042\nevent: token_delta\nretry: 2000\ndata: ")
    assert frame.endswith("\n\n")
    payload = _event(frame)
    assert payload["seq"] == 1042
    assert payload["text"] == "The current"
    assert "text/event-stream" not in frame


def test_format_comment_is_an_sse_heartbeat() -> None:
    assert format_comment() == ": keep-alive\n\n"


def test_replay_from_after_and_no_duplicates(tmp_path: Path) -> None:
    store, bus, thread_id = make_store(tmp_path)
    try:
        for index in range(3):
            store.append_event(thread_id, "token_delta", {"text": str(index)})
        frames = list(
            sse_frames(
                store,
                bus,
                thread_id,
                after=1,
                heartbeat=0.01,
                idle=0.05,
                max_events=2,
            )
        )
        assert [_event(frame)["seq"] for frame in frames] == [2, 3]
        assert [_event(frame)["text"] for frame in frames] == ["1", "2"]
    finally:
        store.close()


def test_live_tail_delivers_events_published_after_the_stream_started(
    tmp_path: Path,
) -> None:
    store, bus, thread_id = make_store(tmp_path)

    def publish_later() -> None:
        time.sleep(0.02)
        store.append_event(thread_id, "token_delta", {"text": "live"})
        bus.publish(thread_id)

    try:
        writer = threading.Thread(target=publish_later)
        writer.start()
        frames = []
        for frame in sse_frames(store, bus, thread_id, heartbeat=0.01, idle=0.3):
            frames.append(frame)
            if frame.startswith("id:") and _event(frame)["text"] == "live":
                break
        writer.join(timeout=1)
        assert any(
            _event(frame)["text"] == "live" for frame in frames if frame.startswith("id:")
        )
    finally:
        store.close()


def test_heartbeat_then_idle_close(tmp_path: Path) -> None:
    store, bus, thread_id = make_store(tmp_path)
    try:
        frames = list(
            sse_frames(store, bus, thread_id, heartbeat=0.01, idle=0.06)
        )
        assert frames
        assert all(frame == ": keep-alive\n\n" for frame in frames)
        assert len(frames) >= 2
    finally:
        store.close()


def test_bus_close_stops_the_stream(tmp_path: Path) -> None:
    store, bus, thread_id = make_store(tmp_path)
    try:
        bus.close(thread_id)
        assert list(sse_frames(store, bus, thread_id, heartbeat=0.01, idle=0.05)) == []
    finally:
        store.close()


def test_auth_expiry_stops_the_stream(tmp_path: Path) -> None:
    store, bus, thread_id = make_store(tmp_path)
    calls = {"n": 0}

    def auth() -> bool:
        calls["n"] += 1
        return calls["n"] <= 1

    try:
        frames = list(
            sse_frames(
                store,
                bus,
                thread_id,
                heartbeat=0.01,
                idle=0.2,
                auth_check=auth,
            )
        )
        assert frames == []
        assert calls["n"] >= 1
    finally:
        store.close()


def test_thread_check_stops_the_stream(tmp_path: Path) -> None:
    store, bus, thread_id = make_store(tmp_path)
    try:
        frames = list(
            sse_frames(
                store,
                bus,
                thread_id,
                heartbeat=0.01,
                idle=0.2,
                thread_check=lambda: False,
            )
        )
        assert frames == []
    finally:
        store.close()


def _seed_batch(store: ChatStore, thread_id: str, count: int = 3) -> None:
    for index in range(count):
        store.append_event(thread_id, "token_delta", {"text": str(index)})


def test_auth_check_gates_each_event_in_a_replayed_batch(tmp_path: Path) -> None:
    """A batch already read from the log is not authority to hand it all off."""

    store, bus, thread_id = make_store(tmp_path)
    _seed_batch(store, thread_id)
    allowed = True

    def auth() -> bool:
        return allowed

    try:
        frames = sse_frames(
            store, bus, thread_id, heartbeat=0.01, idle=0.2, auth_check=auth
        )
        first = next(frames)
        assert _event(first)["seq"] == 1
        allowed = False
        assert list(frames) == []
    finally:
        store.close()


def test_thread_check_gates_each_event_in_a_replayed_batch(tmp_path: Path) -> None:
    store, bus, thread_id = make_store(tmp_path)
    _seed_batch(store, thread_id)
    try:
        frames = sse_frames(
            store,
            bus,
            thread_id,
            heartbeat=0.01,
            idle=0.2,
            thread_check=lambda: store.get_thread(thread_id) is not None,
        )
        assert _event(next(frames))["seq"] == 1
        assert store.soft_delete_thread(thread_id) is True
        assert list(frames) == []
    finally:
        store.close()


def test_bus_close_gates_each_event_in_a_replayed_batch(tmp_path: Path) -> None:
    store, bus, thread_id = make_store(tmp_path)
    _seed_batch(store, thread_id)
    try:
        frames = sse_frames(store, bus, thread_id, heartbeat=0.01, idle=0.2)
        assert _event(next(frames))["seq"] == 1
        bus.close(thread_id)
        assert list(frames) == []
    finally:
        store.close()


def test_a_batch_cut_short_keeps_the_client_cursor_contiguous(
    tmp_path: Path,
) -> None:
    """The unemitted tail is replayed from the last delivered id, in order."""

    store, bus, thread_id = make_store(tmp_path)
    _seed_batch(store, thread_id)
    allowed = True

    def auth() -> bool:
        return allowed

    try:
        frames = sse_frames(
            store, bus, thread_id, heartbeat=0.01, idle=0.2, auth_check=auth
        )
        first = next(frames)
        assert _event(first)["seq"] == 1
        allowed = False
        assert list(frames) == []
        resumed = list(
            sse_frames(
                store,
                bus,
                thread_id,
                after=_event(first)["seq"],
                heartbeat=0.01,
                idle=0.2,
                max_events=2,
            )
        )
        assert [_event(frame)["seq"] for frame in resumed] == [2, 3]
    finally:
        store.close()


@pytest.mark.parametrize("which", ["auth", "thread"])
def test_authority_callback_error_ends_the_stream_without_content(
    tmp_path: Path, which: str
) -> None:
    """A broken authority check is a closed stream, not a leaked exception."""

    store, bus, thread_id = make_store(tmp_path)
    _seed_batch(store, thread_id)
    state = {"calls": 0, "fail": False}

    def authority() -> bool:
        state["calls"] += 1
        if state["fail"]:
            raise RuntimeError("authority unavailable")
        return True

    checks = (
        {"auth_check": authority} if which == "auth" else {"thread_check": authority}
    )
    try:
        frames = sse_frames(
            store, bus, thread_id, heartbeat=0.01, idle=0.2, **checks
        )
        assert _event(next(frames))["seq"] == 1
        state["fail"] = True
        assert list(frames) == []
        assert state["calls"] >= 2
    finally:
        store.close()


def test_authority_callback_base_exception_is_not_swallowed(tmp_path: Path) -> None:
    store, bus, thread_id = make_store(tmp_path)
    _seed_batch(store, thread_id, count=1)

    def auth() -> bool:
        raise KeyboardInterrupt

    try:
        frames = sse_frames(
            store, bus, thread_id, heartbeat=0.01, idle=0.2, auth_check=auth
        )
        with pytest.raises(KeyboardInterrupt):
            next(frames)
    finally:
        store.close()


def _interpose_events_after(
    store: ChatStore, action: Callable[[], None]
) -> None:
    """Run ``action`` once inside an empty ``events_after`` read.

    The read has already observed the log at ``after`` when ``action`` runs, so
    appending and publishing here reproduces the real window between the
    tailer's store read and its condition wait without sleeping.
    """

    real = store.events_after
    fired = {"done": False}

    def wrapper(thread_id: str, after: int = 0, *, limit: int = 500) -> list:
        events = real(thread_id, after, limit=limit)
        if not events and not fired["done"]:
            fired["done"] = True
            action()
        return events

    store.events_after = wrapper  # type: ignore[method-assign]


def test_publish_after_empty_read_is_not_lost_to_the_wait(tmp_path: Path) -> None:
    """A commit+publish between the read and the wait must not sit until the heartbeat."""

    store, bus, thread_id = make_store(tmp_path)

    def commit_after_empty() -> None:
        store.append_event(thread_id, "token_delta", {"text": "raced"})
        bus.publish(thread_id)

    _interpose_events_after(store, commit_after_empty)
    try:
        frames = list(
            sse_frames(
                store, bus, thread_id, heartbeat=0.2, idle=10.0, max_events=1
            )
        )
        assert len(frames) == 1
        assert frames[0].startswith("id:")
        assert _event(frames[0])["text"] == "raced"
    finally:
        store.close()


def test_close_wakes_a_waiter_that_sampled_before_the_close() -> None:
    bus = EventBus()
    entry, generation = bus.watch("ses_close")
    bus.close("ses_close")
    # The close happened after the sample and before the wait: the predicate,
    # not the missed notification, must release the waiter.
    assert bus.wait_for_change(entry, generation, 0.2) is True
    assert bus.is_closed("ses_close") is True


def test_forget_retires_the_sampled_entry_without_aba() -> None:
    bus = EventBus()
    entry, generation = bus.watch("ses_forget")
    bus.publish("ses_forget")
    bus.forget("ses_forget")
    # A waiter still holding the retired entry is released immediately instead
    # of sleeping; a later stream gets a fresh entry and open state.
    assert bus.wait_for_change(entry, generation, 0.2) is True
    fresh, fresh_generation = bus.watch("ses_forget")
    assert fresh is not entry
    assert fresh_generation == 0
    assert bus.is_closed("ses_forget") is False


def test_bus_wait_preserves_timeout_semantics() -> None:
    bus = EventBus()
    assert bus.wait("ses_wait", 0.02) is False


def test_bus_wait_samples_through_watch_so_a_racing_publish_is_not_lost() -> None:
    """``wait`` must take its generation sample from ``watch``, not a split lookup."""

    bus = EventBus()
    real_watch = bus.watch

    def watch_then_publish(thread_id: str) -> tuple[object, int]:
        entry, generation = real_watch(thread_id)
        bus.publish(thread_id)
        return entry, generation

    bus.watch = watch_then_publish  # type: ignore[method-assign]
    # The publish lands after the sample but before the wait: the generation
    # predicate, not the missed notification, releases the waiter.
    assert bus.wait("ses_wait_sample", 0.2) is True
