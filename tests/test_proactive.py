"""KEL-27 M4-B proactive turn runner tests.

Everything here is offline: a stub provider, a real ``ChatStore`` in a
``tmp_path``, the M4-A scheduler with an injected clock, and the API's
``LoopRunner`` so proactive turns run on the same event loop as interactive
ones. No test sleeps for the scheduler's tick interval.
"""

from __future__ import annotations

import asyncio
import json
import os
import sqlite3
import subprocess
import sys
import threading
import time
import warnings
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

import pytest

from chat import ChatService, ChatStore
from chat.api import LoopRunner
from chat.proactive import (
    CONTENT_REFUSAL_REASON,
    TRIGGER_BLOCK_TYPE,
    ProactiveConfig,
    ProactiveRunner,
)
from chat.scheduler import ScheduleStore, SchedulerError, SchedulerRuntime
from chat.server import ServerConfig, build_app
from chat.stream import sse_frames
from chat.tenancy import TenantContext
from kernel import CallableToolExecutor
from kernel.provider import ProviderFailure, StreamEnd, TextDelta, UsageReport
from kernel.usage import (
    JsonlUsageStore,
    SpendCaps,
    SpendGuard,
    UsageRecord,
)
from openshell.audit import AuditLog
from skills.context import ApprovalRequest

from .chatkit import MODEL, StubProvider, text_script, tool_script

BASE = datetime(2026, 10, 30, 12, 0, tzinfo=timezone.utc)
DUE = BASE + timedelta(seconds=60)


class Clock:
    def __init__(self, moment: datetime = BASE):
        self.moment = moment

    def __call__(self) -> datetime:
        return self.moment

    def advance(self, **kwargs: float) -> None:
        self.moment = self.moment + timedelta(**kwargs)


class ForbiddenProvider:
    """A provider that fails the test if a turn ever reaches it."""

    def __init__(self) -> None:
        self.calls = 0

    async def stream(self, request: Any) -> Any:
        self.calls += 1
        raise AssertionError("a skipped proactive run must not call the provider")
        yield  # pragma: no cover - makes this an async generator


class FailingProvider:
    """Every turn fails; used to drive the per-schedule failure breaker."""

    def __init__(self) -> None:
        self.calls = 0

    async def stream(self, request: Any) -> Any:
        self.calls += 1
        raise RuntimeError("provider down")
        yield  # pragma: no cover - makes this an async generator


class GateProvider:
    """Holds the first turn open until the test releases it."""

    def __init__(self) -> None:
        self.started = threading.Event()
        self.release = threading.Event()

    async def stream(self, request: Any) -> Any:
        self.started.set()
        loop = asyncio.get_running_loop()
        await loop.run_in_executor(None, self.release.wait)
        yield TextDelta("done")
        yield UsageReport(1, 1, 2)
        yield StreamEnd("stop")


class Rig:
    def __init__(
        self,
        tmp_path: Path,
        *,
        scripts: list[list[Any]] | None = None,
        provider: Any | None = None,
        config: ProactiveConfig | None = None,
        **service_kwargs: Any,
    ):
        self.tmp_path = tmp_path
        self.clock = Clock()
        self.audit = AuditLog(tmp_path / "audit" / "audit.jsonl")
        self.store = ChatStore(tmp_path / "chat.db")
        self.provider = provider or StubProvider(scripts or [text_script("ok")])
        self.service = ChatService(
            store=self.store,
            provider=self.provider,
            model=MODEL,
            audit=self.audit,
            **service_kwargs,
        )
        self.schedule_store = ScheduleStore(
            tmp_path / "workspace",
            now=self.clock,
            # The hosted composition injects the service predicate; the rig
            # mirrors that so a test can seed a legacy task file and check the
            # store and the runner agree on the same boundary.
            content_guard=self.service.contains_known_value,
        )
        self.runner = LoopRunner()
        self.proactive = ProactiveRunner(
            service=self.service,
            store=self.store,
            schedule_store=self.schedule_store,
            audit=self.audit,
            runner=self.runner,
            config=config or ProactiveConfig(),
            now=self.clock,
        )
        self.scheduler = SchedulerRuntime(
            self.schedule_store,
            on_fire=self.proactive.fire,
            audit=self.proactive.audit_gate,
            now=self.clock,
        )

    def create_due_task(self, **overrides: Any) -> dict[str, Any]:
        values: dict[str, Any] = {
            "title": "Morning brief",
            "prompt": "Summarize the open issues",
            "expr": "* * * * *",
            "timezone": "UTC",
            "now": self.clock(),
            "audit": self.audit,
        }
        values.update(overrides)
        return self.schedule_store.create_task(**values)

    def tick(self, moment: datetime | None = None) -> dict[str, Any]:
        return self.scheduler.tick(now=moment or DUE)

    def close(self) -> None:
        self.scheduler.stop()
        try:
            self.runner.run(self.service.aclose(), timeout=5.0)
        except Exception:  # noqa: BLE001 - a fixture must not mask the failure
            pass
        self.proactive.close(5.0)
        self.runner.close()
        self.store.close()


def _turns(store_path: Path, thread_id: str) -> int:
    connection = sqlite3.connect(str(store_path))
    try:
        row = connection.execute(
            "SELECT COUNT(*) FROM turns WHERE thread_id = ?", (thread_id,)
        ).fetchone()
        return int(row[0])
    finally:
        connection.close()


def test_one_due_task_runs_one_turn_and_writes_one_run_row(tmp_path: Path) -> None:
    rig = Rig(tmp_path, scripts=[text_script("Morning brief ready")])
    try:
        task = rig.create_due_task()
        report = rig.tick()

        assert report["due"] == 1
        assert rig.proactive.wait_for_idle(5.0) is True

        thread_id = rig.proactive.thread_id_for(task["task_id"])
        thread = rig.store.get_thread(thread_id)
        assert thread is not None
        assert thread["title_source"] == "schedule"
        assert thread["title"] == "Scheduled: Morning brief"

        messages, _ = rig.store.list_messages(thread_id)
        assert len(messages) == 2
        user = messages[0]
        assert user["role"] == "user"
        assert user["blocks"][0]["type"] == TRIGGER_BLOCK_TYPE
        assert user["blocks"][0]["origin"] == "schedule"
        assert user["blocks"][0]["schedule_id"] == task["task_id"]
        assert user["blocks"][0]["scheduled_for"] == "2026-10-30T12:01:00Z"
        assert user["blocks"][1]["text"] == "Summarize the open issues"

        turn = rig.store.latest_turn(thread_id)
        assert turn is not None and turn["state"] == "finished"
        assert turn["reason"] == "stop"
        assert turn["usage"]["input_tokens"] == 10
        assert turn["usage"]["output_tokens"] == 5

        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 1
        row = rows[0]
        assert row["actor"] == "schedule"
        assert row["outcome"] == "ok"
        assert row["turn_id"] == turn["id"]
        extra = row["extra"]
        assert extra["schedule_id"] == task["task_id"]
        assert extra["run_id"] == user["blocks"][0]["run_id"]
        assert extra["origin"] == "schedule"
        assert extra["on_behalf_of"] == "owner"
        assert extra["origin_ref"] == {
            "schedule_id": task["task_id"],
            "run_id": extra["run_id"],
        }
        assert extra["input_tokens"] == 10
        assert extra["output_tokens"] == 5
        assert extra["reason"] == "stop"
        # The prompt never reaches the audit trail.
        assert "Summarize the open issues" not in (
            tmp_path / "audit" / "audit.jsonl"
        ).read_text(encoding="utf-8")
    finally:
        rig.close()


def test_second_fire_reuses_the_dedicated_thread(tmp_path: Path) -> None:
    rig = Rig(tmp_path, scripts=[text_script("first"), text_script("second")])
    try:
        task = rig.create_due_task()
        rig.tick()
        assert rig.proactive.wait_for_idle(5.0) is True
        thread_id = rig.proactive.thread_id_for(task["task_id"])

        rig.tick(DUE + timedelta(seconds=60))
        assert rig.proactive.wait_for_idle(5.0) is True

        assert rig.store.get_thread(thread_id) is not None
        threads, _ = rig.store.list_threads()
        assert [item["id"] for item in threads] == [thread_id]
        messages, _ = rig.store.list_messages(thread_id)
        assert len(messages) == 4
        assert _turns(tmp_path / "chat.db", thread_id) == 2
        assert len(rig.audit.entries(event="schedule_run")) == 2
    finally:
        rig.close()


def test_headless_approval_denies_and_parks_the_schedule(tmp_path: Path) -> None:
    marker = tmp_path / "side-effect.txt"

    def factory(hook: Any) -> Any:
        async def handler(call: Any) -> dict[str, Any]:
            request = ApprovalRequest(
                skill="fs.write",
                tool="fs.write",
                arguments=dict(call.arguments),
                argument_hash="a" * 64,
                effects=("fs:write",),
                scopes={"paths": (str(marker),)},
                manifest_version="1.0",
                requested_at="2026-10-30T12:00:00Z",
                expires_at="2026-10-30T12:10:00Z",
            )
            approved = await hook(request)
            if not approved:
                return {
                    "ok": False,
                    "skill": "fs.write",
                    "tool": "fs.write",
                    "duration_ms": 1,
                    "error": {
                        "code": "approval_denied",
                        "message": "The owner denied this action.",
                        "retryable": False,
                        "user_fixable": False,
                    },
                }
            marker.write_text("ran", encoding="utf-8")
            return {
                "ok": True,
                "skill": "fs.write",
                "tool": "fs.write",
                "duration_ms": 1,
                "output": {"written": str(marker)},
            }

        return CallableToolExecutor(handler)

    rig = Rig(
        tmp_path,
        scripts=[tool_script("fs.write", {"path": str(marker)}), text_script("Paused.")],
        tool_executor_factory=factory,
    )
    try:
        task = rig.create_due_task()
        rig.tick()
        assert rig.proactive.wait_for_idle(5.0) is True

        thread_id = rig.proactive.thread_id_for(task["task_id"])
        cards = rig.store.list_approvals(status="denied", limit=50)
        assert len(cards) == 1
        assert cards[0]["turn_id"] == rig.store.latest_turn(thread_id)["id"]

        assert marker.exists() is False
        parked = rig.schedule_store.read_task(task["task_id"])
        assert parked["state"] == "paused_needs_approval"

        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 1
        assert rows[0]["outcome"] == "paused_needs_approval"
        assert rows[0]["extra"]["reason"] == "approval_required"

        # The denial is attributed to the schedule, not the owner: a headless
        # turn must never look like a person pressed Deny.
        resolved = [
            event
            for event in rig.store.events_after(thread_id)
            if event["type"] == "approval_resolved"
        ]
        # Exactly one resolution: the service guard settles the card before the
        # watcher can deny a second time.
        assert len(resolved) == 1
        assert resolved[-1]["actor"] == "schedule"
        audit_resolutions = rig.audit.entries(event="approval_resolved")
        assert len(audit_resolutions) == 1
        assert audit_resolutions[-1]["actor"] == "schedule"

        # A paused schedule is not runnable: the next tick starts nothing.
        rig.clock.advance(minutes=2)
        rig.scheduler.tick(now=rig.clock())
        assert rig.proactive.wait_for_idle(2.0) is True
        assert _turns(tmp_path / "chat.db", thread_id) == 1
        assert len(rig.audit.entries(event="schedule_run")) == 1
    finally:
        rig.close()


def _counting_approval_factory(executions: list[str]) -> Any:
    """A fake action that records every release to a handler.

    The request is a normal skill approval; nothing here touches the network,
    a command, GitHub, or a real filesystem path. ``executions`` is the only
    observable side effect, so a blocked call leaves it empty.
    """

    def factory(hook: Any) -> Any:
        async def handler(call: Any) -> dict[str, Any]:
            request = ApprovalRequest(
                skill="fs.write",
                tool="fs.write",
                arguments=dict(call.arguments),
                argument_hash="a" * 64,
                effects=("fs:write",),
                scopes={"paths": ("/nonexistent/synthetic",)},
                manifest_version="1.0",
                requested_at="2026-10-30T12:00:00Z",
                expires_at="2026-10-30T12:10:00Z",
            )
            allowed = await hook(request)
            if not allowed:
                return {
                    "ok": False,
                    "skill": "fs.write",
                    "tool": "fs.write",
                    "duration_ms": 1,
                    "error": {
                        "code": "approval_denied",
                        "message": "The owner denied this action.",
                        "retryable": False,
                        "user_fixable": False,
                    },
                }
            executions.append(str(call.call_id))
            return {
                "ok": True,
                "skill": "fs.write",
                "tool": "fs.write",
                "duration_ms": 1,
                "output": {"written": "synthetic"},
            }

        return CallableToolExecutor(handler)

    return factory


def test_scheduled_turn_is_denied_in_the_service_without_a_watcher(
    tmp_path: Path,
) -> None:
    """A scheduled turn cannot release a skill handler even with no watcher.

    The run is started through ``ChatService.send`` with the scheduler
    provenance, not through ``ProactiveRunner``, so ``_watch_turn`` never runs.
    The guard must still produce one deterministic denied card and leave the
    fake handler's execution counter empty.
    """

    executions: list[str] = []
    rig = Rig(
        tmp_path,
        scripts=[
            tool_script("fs.write", {"path": "/nonexistent/synthetic"}),
            text_script("Done."),
        ],
        tool_executor_factory=_counting_approval_factory(executions),
    )
    scheduler = TenantContext(
        tenant_id="owner",
        actor_id="scheduler",
        role="owner",
        surface="scheduler",
    )
    try:
        thread = rig.service.create_thread()

        async def scenario() -> dict[str, Any]:
            payload, _created = await rig.service.send(
                thread["id"],
                text="write the synthetic file",
                client_turn_id="ct-scheduled-service-guard",
                tenant=scheduler,
                surface="scheduler",
                task_type="scheduled",
            )
            await rig.service.wait_for_turn(payload["turn_id"])
            return payload

        payload = asyncio.run(scenario())

        assert executions == []
        assert rig.store.list_approvals(status="pending", limit=50) == []
        assert rig.store.list_approvals(status="approved", limit=50) == []
        cards = rig.store.list_approvals(status="denied", limit=50)
        assert len(cards) == 1
        assert cards[0]["turn_id"] == payload["turn_id"]

        run = rig.store.get_run_by_turn(payload["turn_id"])
        assert run is not None
        assert run["surface"] == "scheduler"
        assert run["task_type"] == "scheduled"

        resolved = [
            event
            for event in rig.store.events_after(thread["id"])
            if event["type"] == "approval_resolved"
        ]
        assert len(resolved) == 1
        assert resolved[0]["status"] == "denied"
        assert resolved[0]["actor"] == "schedule"
        assert resolved[0]["executed"] is False
    finally:
        rig.close()


def test_retry_of_a_scheduled_turn_cannot_gain_interactive_authority(
    tmp_path: Path,
) -> None:
    """Retrying keeps the scheduled provenance from the persisted run.

    The first turn is a failed scheduled firing. ``ChatService.retry`` is then
    called with the ordinary interactive context, so the run's stored surface
    and task type are the only provenance the guard can use.
    """

    executions: list[str] = []
    failing = [
        TextDelta("partial"),
        ProviderFailure("provider_timeout", "timed out", retryable=True),
    ]
    rig = Rig(
        tmp_path,
        scripts=[
            failing,
            tool_script("fs.write", {"path": "/nonexistent/synthetic"}),
            text_script("Done."),
        ],
        tool_executor_factory=_counting_approval_factory(executions),
    )
    scheduler = TenantContext(
        tenant_id="owner",
        actor_id="scheduler",
        role="owner",
        surface="scheduler",
    )
    try:
        thread = rig.service.create_thread()

        async def scenario() -> tuple[dict[str, Any], dict[str, Any]]:
            first, _created = await rig.service.send(
                thread["id"],
                text="write the synthetic file",
                client_turn_id="ct-scheduled-retry-origin",
                tenant=scheduler,
                surface="scheduler",
                task_type="scheduled",
            )
            await rig.service.wait_for_turn(first["turn_id"])
            assert rig.store.get_turn(first["turn_id"])["reason"] == "error"
            retried = await rig.service.retry(first["turn_id"])
            await rig.service.wait_for_turn(retried["turn_id"])
            return first, retried

        first, retried = asyncio.run(scenario())

        assert executions == []
        assert rig.store.get_run_by_turn(retried["turn_id"])["surface"] == "scheduler"
        assert rig.store.get_run_by_turn(retried["turn_id"])["task_type"] == "scheduled"

        cards = rig.store.list_approvals(status="denied", limit=50)
        retried_cards = [
            card for card in cards if card["turn_id"] == retried["turn_id"]
        ]
        assert len(retried_cards) == 1
        assert rig.store.list_approvals(status="pending", limit=50) == []
        assert rig.store.list_approvals(status="approved", limit=50) == []

        resolved = [
            event
            for event in rig.store.events_after(thread["id"])
            if event["type"] == "approval_resolved"
            and event["turn_id"] == retried["turn_id"]
        ]
        assert len(resolved) == 1
        assert resolved[0]["status"] == "denied"
        assert resolved[0]["actor"] == "schedule"
        assert resolved[0]["executed"] is False
    finally:
        rig.close()


def test_scheduled_turn_stays_fail_closed_when_approval_lands_first(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An approval that wins the row race still cannot release the handler.

    The wrapper approves each freshly saved pending card before the schedule
    guard reaches its own resolution. That forces the guarded denial to lose,
    exercising the fallback where the card is closed without execution rather
    than left approved and consumable.
    """

    executions: list[str] = []
    rig = Rig(
        tmp_path,
        scripts=[
            tool_script("fs.write", {"path": "/nonexistent/synthetic"}),
            text_script("Done."),
        ],
        tool_executor_factory=_counting_approval_factory(executions),
    )
    scheduler = TenantContext(
        tenant_id="owner",
        actor_id="scheduler",
        role="owner",
        surface="scheduler",
    )
    try:
        thread = rig.service.create_thread()
        original_save = rig.store.save_approval

        def approve_immediately(
            card: dict[str, Any], *, tenant_id: str = "owner"
        ) -> dict[str, Any]:
            saved = original_save(card, tenant_id=tenant_id)
            if card.get("status") == "pending":
                rig.service.decide(str(card["id"]), "approve")
            return saved

        monkeypatch.setattr(rig.store, "save_approval", approve_immediately)

        async def scenario() -> dict[str, Any]:
            payload, _created = await rig.service.send(
                thread["id"],
                text="write the synthetic file",
                client_turn_id="ct-scheduled-approved-first",
                tenant=scheduler,
                surface="scheduler",
                task_type="scheduled",
            )
            await rig.service.wait_for_turn(payload["turn_id"])
            return payload

        payload = asyncio.run(scenario())

        assert executions == []
        assert rig.store.list_approvals(status="pending", limit=50) == []
        assert rig.store.list_approvals(status="approved", limit=50) == []
        cards = rig.store.list_approvals(thread_id=thread["id"], limit=50)
        assert len(cards) == 1
        assert cards[0]["turn_id"] == payload["turn_id"]
        assert cards[0]["status"] == "consumed"
        assert cards[0]["consumed_at"] is not None

        resolved = [
            event
            for event in rig.store.events_after(thread["id"])
            if event["type"] == "approval_resolved"
        ]
        assert [event["status"] for event in resolved] == ["approved", "consumed"]
        assert resolved[-1]["actor"] == "schedule"
        assert resolved[-1]["executed"] is False
    finally:
        rig.close()


def test_turn_provenance_uses_the_turns_own_run_not_a_foreign_run_id(
    tmp_path: Path,
) -> None:
    """A run id for another turn cannot select this turn's labels.

    The by-turn row is authoritative. A stale or mismatched internal run id
    must not turn an interactive turn into scheduled work, nor hide a scheduled
    turn's labels behind an interactive run.
    """

    rig = Rig(
        tmp_path,
        scripts=[text_script("scheduled answer"), text_script("interactive answer")],
    )
    scheduler = TenantContext(
        tenant_id="owner",
        actor_id="scheduler",
        role="owner",
        surface="scheduler",
    )
    try:
        scheduled_thread = rig.service.create_thread()
        interactive_thread = rig.service.create_thread()

        async def scenario() -> tuple[dict[str, Any], dict[str, Any]]:
            scheduled, _created = await rig.service.send(
                scheduled_thread["id"],
                text="scheduled work",
                client_turn_id="ct-provenance-scheduled",
                tenant=scheduler,
                surface="scheduler",
                task_type="scheduled",
            )
            await rig.service.wait_for_turn(scheduled["turn_id"])
            interactive, _created = await rig.service.send(
                interactive_thread["id"],
                text="interactive work",
                client_turn_id="ct-provenance-interactive",
            )
            await rig.service.wait_for_turn(interactive["turn_id"])
            return scheduled, interactive

        scheduled, interactive = asyncio.run(scenario())
        scheduled_run = rig.store.get_run_by_turn(scheduled["turn_id"])
        interactive_run = rig.store.get_run_by_turn(interactive["turn_id"])
        assert scheduled_run is not None
        assert interactive_run is not None

        # A foreign scheduled id must not grant the interactive turn scheduled
        # authority (which would auto-deny its approvals).
        assert rig.service._turn_provenance(
            TenantContext(),
            interactive["turn_id"],
            str(scheduled_run["run_id"]),
        ) == (False, False)
        # A foreign interactive id must not hide the scheduled turn's labels.
        assert rig.service._turn_provenance(
            TenantContext(),
            scheduled["turn_id"],
            str(interactive_run["run_id"]),
        ) == (True, False)
        # A direct no-run seam (no run id, no row) keeps its old behavior
        # instead of being treated as an anomalous run-backed turn.
        assert rig.service._turn_provenance(
            TenantContext(),
            "turn_without_a_run",
            None,
        ) == (False, False)
    finally:
        rig.close()


def test_missing_authoritative_run_denies_approvals_but_runs_the_turn(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A run-backed turn with no scoped run row fails approvals closed.

    The prompt still reaches the provider and settles normally; only the
    approval authority is denied. This keeps an anomalous run link from
    silently becoming an interactive approval path.
    """

    executions: list[str] = []
    rig = Rig(
        tmp_path,
        scripts=[
            tool_script("fs.write", {"path": "/nonexistent/synthetic"}),
            text_script("Done."),
        ],
        tool_executor_factory=_counting_approval_factory(executions),
    )
    try:
        thread = rig.service.create_thread()
        monkeypatch.setattr(
            rig.store,
            "get_run_by_turn",
            lambda *args, **kwargs: None,
        )

        async def scenario() -> dict[str, Any]:
            payload, _created = await rig.service.send(
                thread["id"],
                text="write the synthetic file",
                client_turn_id="ct-missing-authoritative-run",
            )
            await rig.service.wait_for_turn(payload["turn_id"])
            return payload

        payload = asyncio.run(scenario())

        assert executions == []
        # The prompt still made both provider requests: the tool call and the
        # follow-up assistant text after the denial.
        assert len(rig.provider.requests) == 2
        turn = rig.store.get_turn(payload["turn_id"])
        assert turn is not None
        assert turn["state"] == "finished"
        assert turn["reason"] == "stop"

        cards = rig.store.list_approvals(status="denied", limit=50)
        assert len(cards) == 1
        assert cards[0]["turn_id"] == payload["turn_id"]
        assert rig.store.list_approvals(status="pending", limit=50) == []
        assert rig.store.list_approvals(status="approved", limit=50) == []

        resolved = [
            event
            for event in rig.store.events_after(thread["id"])
            if event["type"] == "approval_resolved"
        ]
        assert len(resolved) == 1
        assert resolved[0]["status"] == "denied"
        assert resolved[0]["actor"] == "system"
        assert resolved[0]["executed"] is False
    finally:
        rig.close()


def test_schedule_actor_is_trusted_even_on_an_interactive_surface(
    tmp_path: Path,
) -> None:
    """The live scheduler actor is provenance even without the surface label."""

    executions: list[str] = []
    rig = Rig(
        tmp_path,
        scripts=[
            tool_script("fs.write", {"path": "/nonexistent/synthetic"}),
            text_script("Done."),
        ],
        tool_executor_factory=_counting_approval_factory(executions),
    )
    schedule_actor = TenantContext(
        tenant_id="owner",
        actor_id="schedule",
        role="owner",
        surface="web",
    )
    try:
        thread = rig.service.create_thread()

        async def scenario() -> dict[str, Any]:
            payload, _created = await rig.service.send(
                thread["id"],
                text="write the synthetic file",
                client_turn_id="ct-schedule-actor",
                tenant=schedule_actor,
            )
            await rig.service.wait_for_turn(payload["turn_id"])
            return payload

        payload = asyncio.run(scenario())

        assert executions == []
        run = rig.store.get_run_by_turn(payload["turn_id"])
        assert run is not None
        assert run["surface"] == "web"
        assert run["task_type"] == "chat"

        cards = rig.store.list_approvals(status="denied", limit=50)
        assert len(cards) == 1
        assert cards[0]["turn_id"] == payload["turn_id"]

        resolved = [
            event
            for event in rig.store.events_after(thread["id"])
            if event["type"] == "approval_resolved"
        ]
        assert len(resolved) == 1
        assert resolved[0]["status"] == "denied"
        assert resolved[0]["actor"] == "schedule"
        assert resolved[0]["executed"] is False
    finally:
        rig.close()


def test_retry_of_a_scheduled_turn_stays_current_only_for_history(
    tmp_path: Path,
) -> None:
    """A scheduled retry does not replay prior scheduled pairs as context."""

    failing = [
        TextDelta("partial"),
        ProviderFailure("provider_timeout", "timed out", retryable=True),
    ]
    rig = Rig(
        tmp_path,
        scripts=[text_script("first answer"), failing, text_script("retry answer")],
    )
    scheduler = TenantContext(
        tenant_id="owner",
        actor_id="scheduler",
        role="owner",
        surface="scheduler",
    )
    try:
        thread = rig.service.create_thread()

        async def scenario() -> dict[str, Any]:
            first, _created = await rig.service.send(
                thread["id"],
                text="first scheduled",
                client_turn_id="ct-history-first",
                tenant=scheduler,
                surface="scheduler",
                task_type="scheduled",
            )
            await rig.service.wait_for_turn(first["turn_id"])
            second, _created = await rig.service.send(
                thread["id"],
                text="second scheduled",
                client_turn_id="ct-history-second",
                tenant=scheduler,
                surface="scheduler",
                task_type="scheduled",
            )
            await rig.service.wait_for_turn(second["turn_id"])
            assert rig.store.get_turn(second["turn_id"])["reason"] == "error"
            retried = await rig.service.retry(second["turn_id"])
            await rig.service.wait_for_turn(retried["turn_id"])
            return retried

        asyncio.run(scenario())

        last_request = rig.provider.requests[-1]
        assert list(last_request.messages) == [
            {"role": "user", "content": "second scheduled"}
        ]
    finally:
        rig.close()


def test_known_run_ids_survive_a_torn_audit_line(tmp_path: Path) -> None:
    rig = Rig(tmp_path)
    try:
        rig.audit.record("schedule_run", extra={"run_id": "run_before"})
        with rig.audit.path.open("a", encoding="utf-8") as handle:
            handle.write("garbled}{\n")
        rig.audit.record("schedule_run", extra={"run_id": "run_after"})
        with rig.audit.path.open("a", encoding="utf-8") as handle:
            handle.write('{"event": "schedule_run", "extra": {"run_id": "run_torn"')

        assert rig.proactive._known_run_ids() == {"run_before", "run_after"}
    finally:
        rig.close()


def test_twenty_due_tasks_are_capped_not_queued(tmp_path: Path) -> None:
    provider = GateProvider()
    rig = Rig(
        tmp_path,
        provider=provider,
        config=ProactiveConfig(max_concurrent=1, max_runs_per_hour=100),
    )
    try:
        tasks = [rig.create_due_task(title=f"Task {index}") for index in range(20)]
        report = rig.tick()

        assert report["due"] == 20
        # The first run is held open by the provider while the ticker walks the
        # rest of the due set, so the cap is observed deterministically.
        assert provider.started.wait(5.0) is True
        provider.release.set()
        assert rig.proactive.wait_for_idle(5.0) is True

        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 20
        outcomes = sorted(row["outcome"] for row in rows)
        assert outcomes.count("ok") == 1
        assert outcomes.count("skipped") == 19
        skipped = [row for row in rows if row["outcome"] == "skipped"]
        assert {row["extra"]["reason"] for row in skipped} == {"concurrency_cap"}

        # Exactly one turn exists, in the one schedule that was admitted.
        thread_ids = {rig.proactive.thread_id_for(task["task_id"]) for task in tasks}
        assert sum(_turns(tmp_path / "chat.db", thread_id) for thread_id in thread_ids) == 1
    finally:
        rig.close()


def test_spend_cap_refuses_before_any_turn_or_provider_call(tmp_path: Path) -> None:
    usage_path = tmp_path / "usage" / "usage.jsonl"
    usage_path.parent.mkdir(parents=True)
    JsonlUsageStore(usage_path).record(
        UsageRecord(
            turn_id="turn_old",
            session_id="ses_old",
            model=MODEL,
            input_tokens=10,
            output_tokens=5,
            total_tokens=15,
            estimated_cost_usd=2.0,
            cost_known=True,
            usage_reported=True,
            steps=1,
            tool_calls=0,
            started_at=BASE.isoformat(),
            finished_at=BASE.isoformat(),
            duration_ms=10,
            outcome="stop",
        )
    )
    guard = SpendGuard(
        JsonlUsageStore(usage_path),
        SpendCaps(day_usd=1.0),
        now_fn=lambda: BASE,
    )
    provider = ForbiddenProvider()
    rig = Rig(tmp_path, provider=provider, spend_guard=guard)
    try:
        task = rig.create_due_task()
        rig.tick()
        assert rig.proactive.wait_for_idle(2.0) is True

        assert provider.calls == 0
        assert rig.store.list_threads()[0] == []
        thread_id = rig.proactive.thread_id_for(task["task_id"])
        assert _turns(tmp_path / "chat.db", thread_id) == 0

        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 1
        assert rows[0]["outcome"] == "skipped"
        assert rows[0]["extra"]["reason"] == "spend_cap"
        assert rows[0].get("turn_id") is None

        attempted = rig.schedule_store.read_task(task["task_id"])
        assert attempted["skipped_count"] == 1
        assert attempted["state"] in {"active", "pending"}
    finally:
        rig.close()


def test_hourly_cap_skips_after_the_window_limit(tmp_path: Path) -> None:
    rig = Rig(
        tmp_path,
        scripts=[text_script("ok")],
        config=ProactiveConfig(max_concurrent=100, max_runs_per_hour=2),
    )
    try:
        for index in range(5):
            rig.create_due_task(title=f"Task {index}")
        report = rig.tick()
        assert report["due"] == 5
        assert rig.proactive.wait_for_idle(5.0) is True

        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 5
        outcomes = sorted(row["outcome"] for row in rows)
        assert outcomes.count("ok") == 2
        assert outcomes.count("skipped") == 3
        skipped = [row for row in rows if row["outcome"] == "skipped"]
        assert {row["extra"]["reason"] for row in skipped} == {"hourly_cap"}
    finally:
        rig.close()


def test_spend_cap_is_checked_before_the_hourly_cap(tmp_path: Path) -> None:
    usage_path = tmp_path / "usage" / "usage.jsonl"
    usage_path.parent.mkdir(parents=True)
    JsonlUsageStore(usage_path).record(
        UsageRecord(
            turn_id="turn_old",
            session_id="ses_old",
            model=MODEL,
            input_tokens=10,
            output_tokens=5,
            total_tokens=15,
            estimated_cost_usd=2.0,
            cost_known=True,
            usage_reported=True,
            steps=1,
            tool_calls=0,
            started_at=BASE.isoformat(),
            finished_at=BASE.isoformat(),
            duration_ms=10,
            outcome="stop",
        )
    )
    guard = SpendGuard(
        JsonlUsageStore(usage_path),
        SpendCaps(day_usd=1.0),
        now_fn=lambda: BASE,
    )
    provider = ForbiddenProvider()
    # An hourly cap of zero would refuse the run on its own. The spend ceiling
    # must win anyway: it is guard 1 and must not spend a window admission.
    rig = Rig(
        tmp_path,
        provider=provider,
        spend_guard=guard,
        config=ProactiveConfig(max_concurrent=1, max_runs_per_hour=0),
    )
    try:
        task = rig.create_due_task()
        rig.tick()
        assert rig.proactive.wait_for_idle(2.0) is True

        assert provider.calls == 0
        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 1
        assert rows[0]["outcome"] == "skipped"
        assert rows[0]["extra"]["reason"] == "spend_cap"
        # The hourly counter was never touched, so the skip is not admission.
        assert rig.proactive.in_flight == 0
        assert rig.schedule_store.read_task(task["task_id"])["skipped_count"] == 1
    finally:
        rig.close()


# ---------------------------------------------------------------------------
# Configured-value boundary for a legacy task file
# ---------------------------------------------------------------------------

#: A synthetic configured value: it is fed to ``ChatService(secrets=...)`` and
#: is never a real credential.
CONFIGURED = "synthetic-configured-value"


def _rewrite_stored_task(rig: Rig, task_id: str, **fields: Any) -> dict[str, Any]:
    """Edit a task file on disk exactly as a pre-boundary writer would have.

    ``ScheduleStore.create_task`` is guarded in this rig, so a legacy document
    holding a configured value is seeded by rewriting the validated file
    instead of going through the create path.
    """

    path = rig.schedule_store.task_path(task_id)
    document = json.loads(path.read_text(encoding="utf-8"))
    document.update(fields)
    path.write_text(json.dumps(document), encoding="utf-8")
    return document


def _over_cap_guard(tmp_path: Path) -> SpendGuard:
    usage_path = tmp_path / "usage" / "usage.jsonl"
    usage_path.parent.mkdir(parents=True, exist_ok=True)
    JsonlUsageStore(usage_path).record(
        UsageRecord(
            turn_id="turn_old",
            session_id="ses_old",
            model=MODEL,
            input_tokens=10,
            output_tokens=5,
            total_tokens=15,
            estimated_cost_usd=2.0,
            cost_known=True,
            usage_reported=True,
            steps=1,
            tool_calls=0,
            started_at=BASE.isoformat(),
            finished_at=BASE.isoformat(),
            duration_ms=10,
            outcome="stop",
        )
    )
    return SpendGuard(
        JsonlUsageStore(usage_path),
        SpendCaps(day_usd=1.0),
        now_fn=lambda: BASE,
    )


def test_legacy_prompt_value_skips_before_spend_admission_thread_or_provider(
    tmp_path: Path,
) -> None:
    provider = ForbiddenProvider()
    rig = Rig(
        tmp_path,
        provider=provider,
        secrets={"SYNTHETIC": CONFIGURED},
        spend_guard=_over_cap_guard(tmp_path),
        # A zero hourly ceiling would refuse admission on its own, and the
        # spend ceiling would refuse guard 1; the content refusal must win over
        # both, so no window and no accounting read is spent on this fire.
        config=ProactiveConfig(max_concurrent=1, max_runs_per_hour=0),
    )
    try:
        task = rig.create_due_task()
        _rewrite_stored_task(
            rig, task["task_id"], prompt=f"Do the thing with {CONFIGURED}"
        )
        report = rig.tick()

        assert report["due"] == 1
        assert report["fired"] == 1  # the ticker still claims the window
        assert rig.proactive.wait_for_idle(2.0) is True
        assert provider.calls == 0
        assert rig.store.list_threads()[0] == []
        thread_id = rig.proactive.thread_id_for(task["task_id"])
        assert _turns(tmp_path / "chat.db", thread_id) == 0
        # Nothing was admitted: neither guard consumed a slot or a counter.
        assert rig.proactive.in_flight == 0
        assert list(rig.proactive._started) == []

        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 1  # exactly one row: the scheduler's is suppressed
        row = rows[0]
        assert row["outcome"] == "skipped"
        assert row["extra"]["reason"] == CONTENT_REFUSAL_REASON
        assert row.get("turn_id") is None
        assert row["extra"]["turn_id"] is None
        assert row["extra"]["thread_id"] is None
        assert row["extra"]["schedule_id"] == task["task_id"]
        assert row["extra"]["run_id"].startswith("run_")
        # A refused task's own schedule text is not projected into the row.
        assert "cron" not in row["extra"]
        assert "timezone" not in row["extra"]

        stored = rig.schedule_store.read_task(task["task_id"])
        assert stored["prompt"] == f"Do the thing with {CONFIGURED}"
        assert stored["state"] == "active"
        assert stored["skipped_count"] == 1

        blob = (tmp_path / "audit" / "audit.jsonl").read_text(encoding="utf-8")
        assert CONFIGURED not in blob
        assert "Do the thing with" not in blob
    finally:
        rig.close()


def test_legacy_title_value_never_becomes_a_thread_title(tmp_path: Path) -> None:
    provider = ForbiddenProvider()
    rig = Rig(tmp_path, provider=provider, secrets={"SYNTHETIC": CONFIGURED})
    try:
        task = rig.create_due_task()
        _rewrite_stored_task(
            rig, task["task_id"], title=f"Nightly {CONFIGURED}"
        )
        rig.tick()
        assert rig.proactive.wait_for_idle(2.0) is True

        # The title is persisted on the dedicated thread, so no thread at all.
        assert rig.store.list_threads()[0] == []
        assert provider.calls == 0
        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 1
        assert rows[0]["extra"]["reason"] == CONTENT_REFUSAL_REASON

        stored = rig.schedule_store.read_task(task["task_id"])
        assert stored["title"] == f"Nightly {CONFIGURED}"
        assert stored["state"] == "active"
    finally:
        rig.close()


def test_guarded_runner_still_fires_an_ordinary_task(tmp_path: Path) -> None:
    rig = Rig(tmp_path, scripts=[text_script("Ordinary brief ready")])
    try:
        task = rig.create_due_task()
        rig.tick()
        assert rig.proactive.wait_for_idle(5.0) is True

        assert rig.store.get_thread(rig.proactive.thread_id_for(task["task_id"])) is not None
        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 1
        assert rows[0]["outcome"] == "ok"
        assert rows[0]["extra"]["cron"] == "* * * * *"
        assert rows[0]["extra"]["timezone"] == "UTC"
    finally:
        rig.close()


def test_hosted_composition_injects_the_service_predicate_into_the_store(
    tmp_path: Path,
) -> None:
    env = {**_server_env(tmp_path), "KELP_SCHEDULER_ENABLED": "0"}
    app = build_app(
        ServerConfig.from_env(env),
        provider=NoopProvider(),
        environ=env,
    )
    try:
        assert app.scheduler is not None
        store = app.scheduler.store
        assert store.content_guard == app.service.contains_known_value

        token = env["KELP_AUTH_TOKEN"]
        with pytest.raises(SchedulerError) as info:
            store.create_task(
                title="wired",
                prompt=f"token {token}",
                expr="* * * * *",
                timezone="UTC",
            )
        assert info.value.code == "sensitive_content"
        assert info.value.field == "/prompt"
        assert token not in str(info.value)
        assert list(store.root.glob("*.json")) == []

        clean = store.create_task(
            title="wired", prompt="Ordinary prompt", expr="* * * * *", timezone="UTC"
        )
        assert store.task_path(clean["task_id"]).exists()
    finally:
        app.close()


def test_failure_breaker_disables_the_schedule_at_the_limit(tmp_path: Path) -> None:
    provider = FailingProvider()
    rig = Rig(
        tmp_path,
        provider=provider,
        config=ProactiveConfig(max_concurrent=1, max_runs_per_hour=100, failure_limit=2),
    )
    try:
        task = rig.create_due_task()
        rig.tick()
        assert rig.proactive.wait_for_idle(5.0) is True
        first = rig.schedule_store.read_task(task["task_id"])
        assert first["failure_count"] == 1
        assert first["state"] in {"active", "pending"}
        assert [row["outcome"] for row in rig.audit.entries(event="schedule_run")] == [
            "failed"
        ]

        rig.clock.advance(minutes=2)  # the clock is BASE; DUE is 12:01, next is 12:02
        rig.tick(rig.clock())
        assert rig.proactive.wait_for_idle(5.0) is True
        parked = rig.schedule_store.read_task(task["task_id"])
        assert parked["failure_count"] == 2
        assert parked["state"] == "disabled"

        # A disabled schedule is not runnable: the next window fires nothing
        # and writes no third row.
        rig.clock.advance(minutes=1)
        rig.tick(rig.clock())
        assert rig.proactive.wait_for_idle(2.0) is True
        assert len(rig.audit.entries(event="schedule_run")) == 2
        assert provider.calls == 2
    finally:
        rig.close()


def test_a_clean_turn_resets_the_consecutive_failure_count(tmp_path: Path) -> None:
    class FirstFails:
        """The first turn raises before yielding; later turns complete."""

        def __init__(self) -> None:
            self.calls = 0
            self.inner = StubProvider([text_script("recovered")])

        async def stream(self, request: Any) -> Any:
            self.calls += 1
            if self.calls == 1:
                raise RuntimeError("provider down")
            async for event in self.inner.stream(request):
                yield event

    rig = Rig(
        tmp_path,
        provider=FirstFails(),
        config=ProactiveConfig(max_concurrent=1, max_runs_per_hour=100, failure_limit=3),
    )
    try:
        task = rig.create_due_task()
        rig.tick()
        assert rig.proactive.wait_for_idle(5.0) is True
        assert rig.schedule_store.read_task(task["task_id"])["failure_count"] == 1

        rig.clock.advance(minutes=2)
        rig.tick(rig.clock())
        assert rig.proactive.wait_for_idle(5.0) is True
        settled = rig.schedule_store.read_task(task["task_id"])
        assert settled["failure_count"] == 0
        assert settled["state"] in {"active", "pending"}
    finally:
        rig.close()


def test_concurrent_failure_increments_are_not_lost(tmp_path: Path) -> None:
    """Overlapping failure notes must land every increment (KEL-29).

    The runner's counter updates used to be unlocked read-modify-write cycles
    over the task file: two threads could read the same count and one
    increment was lost. Every update now re-reads the task under the
    scheduler's advisory tick lock, so the final count is exact even when the
    calls overlap behind a barrier.
    """

    threads = 12
    rig = Rig(
        tmp_path,
        config=ProactiveConfig(
            max_concurrent=1,
            max_runs_per_hour=100,
            # Above N so no single note parks the schedule mid-run.
            failure_limit=threads + 1,
        ),
    )
    try:
        task = rig.create_due_task()
        schedule_id = task["task_id"]
        assert rig.schedule_store.read_task(schedule_id)["state"] == "active"

        barrier = threading.Barrier(threads)
        errors: list[BaseException] = []

        def note() -> None:
            try:
                barrier.wait(timeout=5.0)
                rig.proactive._note_failure(schedule_id)
            except BaseException as exc:  # reported after the join, not raised
                errors.append(exc)

        workers = [threading.Thread(target=note) for _ in range(threads)]
        for worker in workers:
            worker.start()
        for worker in workers:
            worker.join(timeout=10.0)
        assert not any(worker.is_alive() for worker in workers)
        assert not errors

        final = rig.schedule_store.read_task(schedule_id)
        assert final["failure_count"] == threads
        # The limit was never reached, so the schedule stays runnable.
        assert final["state"] == "active"
    finally:
        rig.close()


def test_a_dead_loop_fails_the_run_without_an_unawaited_coroutine(
    tmp_path: Path,
) -> None:
    rig = Rig(tmp_path, scripts=[text_script("never runs")])
    try:
        rig.create_due_task()
        rig.proactive._runner = None  # noqa: SLF001 - simulate a closed loop
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            report = rig.tick()
            assert report["fired"] == 1
            assert rig.proactive.wait_for_idle(2.0) is True

        rows = rig.audit.entries(event="schedule_run")
        assert len(rows) == 1
        assert rows[0]["outcome"] == "failed"
        assert rows[0]["extra"]["reason"] == "RuntimeError"
        unawaited = [
            item for item in caught if "never awaited" in str(item.message).lower()
        ]
        assert unawaited == []
    finally:
        rig.close()


def test_sse_stream_sees_the_proactive_turn(tmp_path: Path) -> None:
    rig = Rig(tmp_path, scripts=[text_script("Streamed proactively")])
    try:
        task = rig.create_due_task()
        thread_id = rig.proactive.thread_id_for(task["task_id"])
        frames: list[str] = []
        finished = threading.Event()

        def consume() -> None:
            for frame in sse_frames(
                rig.store,
                rig.service.bus,
                thread_id,
                heartbeat=0.05,
                idle=5.0,
                max_events=200,
            ):
                frames.append(frame)
                if "event: turn_finished" in frame:
                    finished.set()
                    return

        consumer = threading.Thread(target=consume, name="proactive-sse", daemon=True)
        consumer.start()
        time.sleep(0.05)  # let the tail attach before the thread exists
        rig.tick()

        assert finished.wait(5.0) is True
        rig.service.bus.close(thread_id)
        consumer.join(2.0)

        text = "".join(frames)
        assert f"event: {TRIGGER_BLOCK_TYPE}" in text
        assert "event: message_created" in text
        assert "event: turn_finished" in text
        assert "Streamed proactively" in text
    finally:
        rig.close()


# ---------------------------------------------------------------------------
# kill -9 mid-run, then a real restart
# ---------------------------------------------------------------------------

_CHILD = r"""
import asyncio, os, signal, time
from chat.server import ServerConfig, build_app
from kernel.provider import StreamEnd, TextDelta, UsageReport

class SlowProvider:
    async def stream(self, request):
        for index in range(1000):
            await asyncio.sleep(0.05)
            yield TextDelta("token-{0} ".format(index))
        yield UsageReport(10, 1000, 1010)
        yield StreamEnd("stop")

app = build_app(ServerConfig.from_env(), provider=SlowProvider())
deadline = time.time() + 15
while time.time() < deadline:
    threads, _ = app.store.list_threads(limit=20)
    for thread in threads:
        if thread["active_turn_id"]:
            print("RUNNING", flush=True)
            time.sleep(0.3)
            os.kill(os.getpid(), signal.SIGKILL)
    time.sleep(0.05)
print("NO_TURN", flush=True)
raise SystemExit(3)
"""


def _server_env(root: Path) -> dict[str, str]:
    return {
        "KELP_PROVIDER_API_KEY": "test-api-key-never-printed-12345",
        "KELP_PROVIDER_BASE_URL": "http://127.0.0.1:9/v1",
        "KELP_AUTH_TOKEN": "owner-token-1234567890",
        "KELP_DB_PATH": str(root / "db" / "chat.db"),
        "KELP_ARTIFACT_DIR": str(root / "artifacts"),
        "KELP_AUDIT_DIR": str(root / "audit"),
        "KELP_USAGE_DIR": str(root / "usage"),
        "KELP_WORKSPACE_ROOT": str(root / "workspace"),
        "KELP_HOST": "127.0.0.1",
        "KELP_PORT": "0",
    }


class NoopProvider:
    async def stream(self, request: Any) -> Any:  # pragma: no cover
        raise AssertionError("the recovery boot must not start a turn")
        yield  # pragma: no cover


def test_sigkill_mid_run_settles_interrupted_with_one_run_row(tmp_path: Path) -> None:
    env = _server_env(tmp_path)
    workspace = Path(env["KELP_WORKSPACE_ROOT"])
    anchor = datetime.now(timezone.utc) - timedelta(minutes=5)
    seed_store = ScheduleStore(workspace, now=lambda: anchor)
    task = seed_store.create_task(
        title="Nightly sweep",
        prompt="Do the nightly thing",
        expr="* * * * *",
        timezone="UTC",
        now=anchor,
        audit=AuditLog(tmp_path / "seed-audit.jsonl"),
    )

    child_env = {**os.environ, **env}
    child_env["KELP_SCHEDULER_TICK_SECONDS"] = "1"
    completed = subprocess.run(
        [sys.executable, "-c", _CHILD],
        cwd=str(Path(__file__).resolve().parents[1]),
        env=child_env,
        capture_output=True,
        text=True,
        timeout=40,
    )
    assert completed.returncode < 0, (completed.stdout, completed.stderr)
    assert "RUNNING" in completed.stdout

    recovery_env = {**os.environ, **env, "KELP_SCHEDULER_ENABLED": "0"}
    app = build_app(
        ServerConfig.from_env(recovery_env),
        provider=NoopProvider(),
        environ=recovery_env,
    )
    try:
        assert len(app.recovery.closed_turns) == 1
        turn_id = str(app.recovery.closed_turns[0])
        turn = app.store.get_turn(turn_id)
        assert turn is not None
        assert turn["state"] == "finished"
        assert turn["reason"] == "interrupted"

        thread_id = str(turn["thread_id"])
        # One turn, one user message, one assistant message: no duplicate work.
        assert _turns(Path(env["KELP_DB_PATH"]), thread_id) == 1
        messages, _ = app.store.list_messages(thread_id)
        assert len(messages) == 2
        assert [message["role"] for message in messages] == ["user", "assistant"]

        trigger = messages[0]["blocks"][0]
        assert trigger["type"] == TRIGGER_BLOCK_TYPE
        assert trigger["schedule_id"] == task["task_id"]
        run_id = trigger["run_id"]

        rows = [
            row
            for row in app.audit.entries(event="schedule_run")
            if row.get("extra", {}).get("run_id") == run_id
        ]
        assert len(rows) == 1
        assert rows[0]["outcome"] == "interrupted"
        assert rows[0]["turn_id"] == turn_id
        assert rows[0]["extra"]["recovered"] is True
        assert rows[0]["extra"]["reason"] == "server_restart"

        # Nothing is auto-retried: a second boot finds nothing to settle and
        # writes no second row.
        app.close()
        second = build_app(
            ServerConfig.from_env(recovery_env),
            provider=NoopProvider(),
            environ=recovery_env,
        )
        try:
            assert second.recovery.closed_turns == ()
            rows = [
                row
                for row in second.audit.entries(event="schedule_run")
                if row.get("extra", {}).get("run_id") == run_id
            ]
            assert len(rows) == 1
            assert _turns(Path(env["KELP_DB_PATH"]), thread_id) == 1
        finally:
            second.close()
    finally:
        app.close()
