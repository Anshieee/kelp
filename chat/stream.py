"""SSE framing, replay, and fan-out for one thread (KEL-8 §4).

The persisted event log is the source of truth. A stream replays every event
with ``seq > after`` and then tails the live log; a slow consumer is
disconnected and recovers by reconnecting with its last id. Frames are plain
strings so any HTTP adapter can write them.
"""

from __future__ import annotations

import _thread
import json
import threading
import time
from typing import Any, Callable, Iterator, Mapping

from .store import ChatStore

__all__ = [
    "HEARTBEAT_SECONDS",
    "IDLE_SECONDS",
    "RETRY_MS",
    "EventBus",
    "format_comment",
    "format_event",
    "sse_frames",
]

RETRY_MS = 2000
HEARTBEAT_SECONDS = 15.0
IDLE_SECONDS = 300.0


class _Entry:
    """One thread's wake state: a shared-lock condition and change generation.

    The condition wraps the bus lock, so sampling the generation, the tailer's
    "did anything change?" check, and every producer's notify all run under the
    same mutex. ``live`` goes ``False`` when the entry is forgotten; a waiter
    still holding the retired entry wakes and re-registers instead of sleeping
    out its timeout on a condition nothing will notify again.
    """

    __slots__ = ("closed", "condition", "generation", "live")

    def __init__(self, lock: _thread.LockType) -> None:
        self.condition = threading.Condition(lock)
        self.generation = 0
        self.closed = False
        self.live = True


class EventBus:
    """Wakes tailing streams after an event is persisted.

    The store, not the bus, carries the data: a missed wake-up only means the
    next heartbeat re-reads the log. A tailer samples the change generation
    before reading the log and re-checks it under the wait lock, so a publish
    that lands between the read and the wait is observed as a changed
    predicate instead of being lost until the heartbeat.
    """

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._entries: dict[str, _Entry] = {}

    def _entry_locked(self, thread_id: str) -> _Entry:
        entry = self._entries.get(thread_id)
        if entry is None:
            entry = _Entry(self._lock)
            self._entries[thread_id] = entry
        return entry

    def _advance_locked(self, entry: _Entry) -> None:
        """Bump the change generation and wake waiters.

        The caller must hold the bus lock, which is also this entry's
        condition lock. Doing the lookup, the mutation, and the notification in
        one critical section keeps a concurrent :meth:`forget` from retiring or
        replacing the entry between them, so a publish or close can never
        mutate state that is no longer reachable from ``_entries``.
        """

        entry.generation += 1
        entry.condition.notify_all()

    def watch(self, thread_id: str) -> tuple[_Entry, int]:
        """Return the thread's wake entry and its current generation.

        Sample this before reading the store and hand both back to
        :meth:`wait_for_change`; the generation moves on every publish, close,
        or forget, so a change racing the read is not lost.
        """

        with self._lock:
            entry = self._entry_locked(thread_id)
            return entry, entry.generation

    def wait_for_change(
        self, entry: _Entry, generation: int, timeout: float
    ) -> bool:
        """Wait until ``entry`` moves past ``generation`` or ``timeout`` ends.

        The predicate is evaluated while holding the same lock publish, close,
        and forget use for their notification, which closes the gap between
        the tailer's store read and its block.
        """

        with entry.condition:
            if (
                not entry.live
                or entry.closed
                or entry.generation != generation
            ):
                return True
            return entry.condition.wait(timeout=timeout)

    def publish(self, thread_id: str) -> None:
        with self._lock:
            self._advance_locked(self._entry_locked(thread_id))

    def wait(self, thread_id: str, timeout: float) -> bool:
        """Block up to ``timeout`` for a publish, close, or forget.

        Kept for callers that only need a wake-up signal. The sample and the
        wait share :meth:`watch`, so a change that lands between this call's
        own sample and its wait still releases it.
        """

        entry, generation = self.watch(thread_id)
        return self.wait_for_change(entry, generation, timeout)

    def close(self, thread_id: str) -> None:
        with self._lock:
            entry = self._entry_locked(thread_id)
            entry.closed = True
            self._advance_locked(entry)

    def is_closed(self, thread_id: str) -> bool:
        with self._lock:
            entry = self._entries.get(thread_id)
            return entry is not None and entry.closed

    def forget(self, thread_id: str) -> None:
        with self._lock:
            entry = self._entries.pop(thread_id, None)
            if entry is None:
                return
            # The bus lock is this entry's condition lock, so retiring it and
            # notifying happen inside one critical section: a waiter cannot
            # slip between a stale predicate check and a wait on dead state.
            entry.live = False
            entry.generation += 1
            entry.condition.notify_all()


def format_event(event: Mapping[str, Any], *, retry: int = RETRY_MS) -> str:
    seq = int(event["seq"])
    event_type = str(event["type"])
    data = json.dumps(event, ensure_ascii=True, separators=(",", ":"), default=str)
    return (
        f"id: {seq}\n"
        f"event: {event_type}\n"
        f"retry: {retry}\n"
        f"data: {data}\n\n"
    )


def format_comment(text: str = "keep-alive") -> str:
    return f": {text}\n\n"


def sse_frames(
    store: ChatStore,
    bus: EventBus,
    thread_id: str,
    *,
    after: int = 0,
    heartbeat: float = HEARTBEAT_SECONDS,
    idle: float = IDLE_SECONDS,
    auth_check: Callable[[], bool] | None = None,
    thread_check: Callable[[], bool] | None = None,
    batch: int = 200,
    max_events: int | None = None,
    clock: Callable[[], float] = time.monotonic,
) -> Iterator[str]:
    """Yield SSE frames until the client, auth, or the idle limit closes us.

    A batch read from the log is data, not permission: every event is checked
    immediately before its ``yield``. A frame already handed to the adapter
    cannot be recalled (SSE has no retraction); only frames not yet yielded
    are gated. ``last`` advances only for emitted events, so a reconnect
    resumes without a gap or duplicate. The wake predicate is sampled before
    the store read and re-checked under the bus lock, so a publish landing
    between the read and the wait re-reads instead of sleeping to heartbeat.
    An authority callback that raises is treated as unauthorized; system-level
    ``BaseException`` cancellation still propagates.
    """

    def still_authorized() -> bool:
        try:
            if auth_check is not None and not auth_check():
                return False
            if thread_check is not None and not thread_check():
                return False
        except Exception:  # noqa: BLE001 - authority faults fail closed
            return False
        return not bus.is_closed(thread_id)

    last = max(0, int(after or 0))
    started = clock()
    emitted = 0
    while True:
        if not still_authorized():
            return

        entry, observed = bus.watch(thread_id)
        events = store.events_after(thread_id, last, limit=batch)
        if events:
            for event in events:
                if not still_authorized():
                    return
                yield format_event(event)
                last = int(event["seq"])
                emitted += 1
                if max_events is not None and emitted >= max_events:
                    return
            started = clock()
            continue

        if clock() - started >= idle:
            return
        timeout = min(max(heartbeat, 0.0), max(0.0, idle - (clock() - started)))
        if timeout <= 0:
            return
        signalled = bus.wait_for_change(entry, observed, timeout)
        if not signalled:
            if not still_authorized():
                return
            yield format_comment()
