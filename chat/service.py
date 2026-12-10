"""Chat orchestration around the kernel loop (KEL-8).

One turn: validate and persist the user message, run ``AgentLoop``, translate
its typed events into the chat wire log, derive cards from envelopes, and close
the turn exactly once. Approvals come from two places and share one card:
``skills.context.ApprovalRequest`` (skill hook) and KEL-7
``openshell.ApprovalStore`` objects (exec gate). Budgets are the kernel's
``TurnBudget``; this layer never invents its own limits.
"""

from __future__ import annotations

import asyncio
import contextlib
import math
import re
import sqlite3
import threading
import time
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Awaitable, Callable, Mapping, Sequence

import httpx

from kernel import (
    AgentLoop,
    CancelToken,
    ChatRequest,
    KernelConfig,
    TurnBudget,
)
from kernel import events as kernel_events
from kernel.providers.openai_compatible import completion_payload
from kernel.text_filter import ConfiguredTextFilter
from kernel.usage import SpendGuard, SpendState, UsageStore, state_payload
from openshell.approvals import ApprovalStore
from openshell.audit import AuditLog
from openshell.errors import (
    ApprovalAlreadyUsed,
    ApprovalDenied,
    ApprovalExpired,
    ApprovalNotGranted,
    ApprovalNotFound,
)
from payments.billing import BillingSink, CountingBillingSink
from payments.entitlements import (
    EntitlementDecision,
    EntitlementStore,
    StaticEntitlementStore,
)
from skills.context import ApprovalRequest as SkillApprovalRequest
from skills.loader import SkillRegistry

from . import cards
from .artifacts import (
    HANDLE_RE,
    PREVIEW_ROWS_DEFAULT,
    ArtifactError,
    ArtifactRegistry,
    tenant_workspace_root,
)
from .errors import ChatError
from .logging import current_request_id, log
from .metrics import Metrics, get_metrics
from .runs import RunError, RunRecorder, RunStatus
from .store import (
    APPROVAL_TRANSITIONS,
    LIVE_TURN_STATES,
    ChatStore,
    SkillApprovalExecution,
    ThreadBusyError,
    iso_now,
    new_id,
)
from .stream import EventBus
from .tenancy import (
    OWNER_TENANT_ID,
    SURFACES,
    TenantContext,
    current_tenant,
    tenant_for,
)
from .tool_guard import GuardedRegistryToolExecutor
from .tool_projection import BUILTIN_TOOLS, ToolProjection

__all__ = ["ChatService", "MESSAGE_STATUS_BY_REASON", "TurnBudget"]

MESSAGE_STATUS_BY_REASON = {
    "stop": "complete",
    "length": "complete",
    "budget": "error",
    "error": "error",
    "cancelled": "stopped",
    "interrupted": "interrupted",
}

#: CHAT_SPEC §5.4: a finished turn may be retried when the *message status* its
#: reason maps to is one of these. Turns store the reason (``cancelled``,
#: ``budget``, ...), not the status, so the lookup goes through
#: ``MESSAGE_STATUS_BY_REASON``; an unknown reason is not retryable.
_RETRYABLE_MESSAGE_STATUSES = frozenset({"error", "stopped", "interrupted"})

#: P3-1: how a finished chat turn settles its run. ``stop`` and ``length`` are
#: normal completions; a budget stop and a crash are failures; a client Stop is
#: ``cancelled`` and a shutdown is ``interrupted``.
_RUN_STATUS_BY_REASON = {
    "stop": RunStatus.COMPLETED,
    "length": RunStatus.COMPLETED,
    "budget": RunStatus.FAILED,
    "error": RunStatus.FAILED,
    "cancelled": RunStatus.CANCELLED,
    "interrupted": RunStatus.INTERRUPTED,
}
_MAX_TEXT_CHARS = 8000
# Qualification-only transcript bounds, measured in strict UTF-8 bytes. They
# are enforced solely when ``ChatService`` is composed with
# ``qualification_history_limits=True`` on the selected history plus exactly
# one current prompt. The ordinary path keeps the existing character and store
# byte budgets.
_QUALIFICATION_MESSAGE_BYTES = 4096
_QUALIFICATION_REQUEST_BYTES = 16384
#: The sealed Local bridge/projector accepts at most 31 messages and a raw
#: provider JSON body of at most 64 KiB (`sidecar_wire::MAX_MESSAGES` and
#: `MAX_RAW_BYTES`). Content-byte limits alone do not bound either: JSON
#: escaping can multiply a fitting transcript past the raw cap.
_QUALIFICATION_MAX_MESSAGES = 31
_QUALIFICATION_RAW_BYTES = 64 * 1024
_QUALIFICATION_MODEL = "kelp-preview-local"
_QUALIFICATION_MAX_TOKENS = 4096
_QUALIFICATION_MIN_TEMPERATURE = 0.0
_QUALIFICATION_MAX_TEMPERATURE = 2.0

# The existing configured-value policy: only exact strings of at least four
# characters are captured for redaction and the ingress predicate.
_MIN_SECRET_VALUE_CHARS = 4
_MAX_ATTACHMENTS = 5
_MAX_DECISION_NOTE = 200

# Stop: the cooperative token is enough for a normal turn, but a provider
# stream that does not yield cannot see it, so a hard cancel is armed. While a
# human decision is in flight the hammer is deferred: cancelling there could
# leave an approved card with no waiter left to consume it.
_HARD_CANCEL_DELAY = 0.05
_HARD_CANCEL_RETRY = 0.25
_HARD_CANCEL_ATTEMPTS = 40
_APPROVAL_POLL_SECONDS = 0.05

#: The proactive runner's trusted provenance labels. A scheduled turn is
#: non-interactive work: it may display a card but it cannot approve its own
#: side effects. Keep these in sync with ``chat.proactive`` (which cannot be
#: imported here without a cycle) and ``runs.SURFACES``.
_SCHEDULER_SURFACE = "scheduler"
_SCHEDULED_TASK_TYPE = "scheduled"
_SCHEDULE_ACTOR = "schedule"

#: A tool name and an error code reach logs, audit entries, and metric labels.
#: Both are bounded so a model-authored string cannot create unbounded label
#: cardinality or a multi-kilobyte log line; a name outside the offered set
#: collapses to one fixed bucket instead of becoming its own series.
_MAX_TOOL_NAME_CHARS = 64
_MAX_ERROR_CODE_CHARS = 64
_UNKNOWN_TOOL = "unknown"
#: Error codes are internal tokens (``provider_error``, ``RuntimeError``). A
#: provider-authored value that does not look like one is replaced by the fixed
#: ``unknown`` bucket: the code reaches audit and log sinks, and only a
#: verified shape belongs there. A leading underscore is allowed so a private
#: exception class still logs as its class name.
_ERROR_CODE_RE = re.compile(r"[A-Za-z0-9_][A-Za-z0-9._:-]*")


def _declared_tool_name(spec: Any) -> str | None:
    """Read the tool name from a model-facing spec or a plain declaration."""

    if not isinstance(spec, Mapping):
        return None
    name = spec.get("name")
    if not isinstance(name, str):
        function = spec.get("function")
        name = function.get("name") if isinstance(function, Mapping) else None
    if not isinstance(name, str):
        return None
    name = name.strip()
    return name or None


def _shorten(value: str, limit: int) -> str:
    return value if len(value) <= limit else value[:limit]


def _error_code(value: Any) -> str | None:
    """A bounded, inert error code, or ``None`` when the value is unusable."""

    if not isinstance(value, str):
        return None
    code = value.strip()
    if not code:
        return None
    if not _ERROR_CODE_RE.fullmatch(code):
        return "unknown"
    return _shorten(code, _MAX_ERROR_CODE_CHARS)


def _artifact_key(value: Any) -> tuple[str, str] | None:
    """``(handle, kind)`` for an artifact reference, or ``None`` if unusable.

    Used on the settled tool output's ``artifact`` block, which the registry
    already validated. Only an exact plain dict and exact strings are read: a
    Mapping subclass would run its own accessors, and the shape check keeps a
    custom executor's malformed envelope from reaching the projection code.
    """

    if type(value) is not dict:
        return None
    handle = value.get("handle")
    kind = value.get("kind")
    if type(handle) is not str or not HANDLE_RE.match(handle):
        return None
    if type(kind) is not str or kind not in {"pdf", "csv"}:
        return None
    return handle, kind


def _docs_reference(arguments: Any) -> tuple[str, str] | None:
    """The reference a ``docs.answer`` call requested, from its arguments."""

    if type(arguments) is not dict:
        return None
    return _artifact_key(
        {"handle": arguments.get("artifact"), "kind": arguments.get("kind")}
    )


@dataclass
class _TurnState:
    turn: dict[str, Any]
    thread_id: str
    user_id: str
    assistant_id: str
    model: str
    tenant: TenantContext = field(default_factory=TenantContext)
    run_id: str | None = None
    blocks: list[dict[str, Any]] = field(default_factory=list)
    sources: list[dict[str, Any]] = field(default_factory=list)
    sources_total: int = 0
    text_open: bool = False
    steps: int = 0
    tool_calls: int = 0
    input_tokens: int = 0
    output_tokens: int = 0
    estimated_cost_usd: float | None = None
    usage_persisted: bool = False
    finished: bool = False
    started_mono: float = 0.0
    #: Last kernel or executor error code seen for this turn, used only for
    #: logs and audit (never for a metric label).
    error_code: str | None = None
    #: ``docs.answer`` call id -> ``(handle, kind)`` exactly as the model asked
    #: for it, recorded when the call starts. The settled envelope must describe
    #: that same reference before this layer projects a card, sources, or the
    #: raw result. Ephemeral and bounded by the turn's tool-call budget: an
    #: entry is popped when its call settles and the whole map is cleared when
    #: the turn finishes.
    requested_artifacts: dict[str, tuple[str, str]] = field(default_factory=dict)
    #: Trusted provenance: true when this turn acts for the scheduler (or a
    #: retry of such a run). Scheduled work has no approval authority, so the
    #: approval hook denies before any handler can be released, regardless of
    #: card visibility or the proactive watcher.
    scheduled: bool = False
    #: Fail-closed approval denial for a run-backed turn whose authoritative
    #: tenant-scoped run row is missing. The prompt still runs; only approval
    #: authority is removed.
    approvals_denied: bool = False


class _ScopedArtifacts:
    """Tenant check in front of :class:`ArtifactRegistry`.

    The registry now resolves storage per tenant; this wrapper keeps the
    router-facing surface unchanged and makes a foreign handle the same
    ``artifact_not_found`` as an unknown one. It also binds the request tenant
    (or an explicit one) into every registry call.
    """

    def __init__(self, registry: ArtifactRegistry, store: ChatStore):
        self._registry = registry
        self._store = store

    def __getattr__(self, name: str) -> Any:
        return getattr(self._registry, name)

    @staticmethod
    def _context(tenant: TenantContext | str | None) -> TenantContext:
        return tenant_for(tenant)

    def _owned(
        self, handle: str, tenant: TenantContext | str | None
    ) -> TenantContext:
        context = self._context(tenant)
        if self._store.get_artifact(handle, tenant_id=context.tenant_id) is None:
            raise ArtifactError(
                "artifact_not_found", "That file isn't available any more."
            )
        return context

    def get(
        self,
        handle: str,
        *,
        thread_id: str | None = None,
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        context = self._owned(handle, tenant)
        return self._registry.get(
            handle, thread_id=thread_id, tenant=context
        )

    def card(
        self,
        handle: str,
        *,
        thread_id: str | None = None,
        rows: int = PREVIEW_ROWS_DEFAULT,
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        context = self._owned(handle, tenant)
        return self._registry.card(
            handle, thread_id=thread_id, rows=rows, tenant=context
        )

    def claim(
        self,
        handle: str,
        thread_id: str,
        *,
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        context = self._owned(handle, tenant)
        return self._registry.claim(handle, thread_id, tenant=context)

    def preview(
        self,
        handle: str,
        *,
        rows: int = PREVIEW_ROWS_DEFAULT,
        thread_id: str | None = None,
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        context = self._owned(handle, tenant)
        return self._registry.preview(
            handle, rows=rows, thread_id=thread_id, tenant=context
        )

    def content(
        self,
        handle: str,
        *,
        thread_id: str | None = None,
        download: bool = False,
        range_header: str | None = None,
        tenant: TenantContext | str | None = None,
    ) -> Any:
        context = self._owned(handle, tenant)
        return self._registry.content(
            handle,
            thread_id=thread_id,
            download=download,
            range_header=range_header,
            tenant=context,
        )

    def save_upload(
        self,
        filename: str,
        data: bytes,
        *,
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        context = self._context(tenant)
        return self._registry.save_upload(filename, data, tenant=context)

    def resolve_attached(
        self,
        handle: str,
        *,
        thread_id: str,
        kind: str,
        tenant: TenantContext | str | None = None,
    ) -> tuple[dict[str, Any], Path]:
        context = self._context(tenant)
        return self._registry.resolve_attached(
            handle, thread_id=thread_id, kind=kind, tenant=context
        )


class _TurnArtifactResolver:
    """The scoped artifact resolver for one authenticated turn.

    A model-selected ``artifact:<token>`` is not authority by itself: the row
    must belong to the turn's tenant, be attached to the turn's thread, and
    carry the requested kind. Anything else, including a turn with no thread,
    resolves to ``None`` so the registry refuses before it hands the handler a
    path, opens a file, or touches an index. The registry's own lookup stays
    the only interpreter of the handle, and this object is consulted once per
    ``docs.answer`` call; it is never placed on the handler's context.
    """

    def __init__(
        self,
        artifacts: _ScopedArtifacts,
        *,
        thread_id: str | None,
        tenant: TenantContext | str | None,
    ):
        self._artifacts = artifacts
        self._thread_id = thread_id
        self._tenant = tenant

    def resolve(self, handle: str, kind: str) -> Path | None:
        if not isinstance(handle, str) or not isinstance(kind, str):
            return None
        if not isinstance(self._thread_id, str) or not self._thread_id:
            return None
        try:
            _meta, path = self._artifacts.resolve_attached(
                handle,
                thread_id=self._thread_id,
                kind=kind,
                tenant=self._tenant,
            )
        except ArtifactError:
            return None
        return path


class ChatService:
    def __init__(
        self,
        *,
        store: ChatStore,
        provider: Any | None = None,
        registry: SkillRegistry | None = None,
        artifacts: ArtifactRegistry | None = None,
        approvals: ApprovalStore | None = None,
        usage_store: UsageStore | None = None,
        budget: TurnBudget | None = None,
        model: str | None = None,
        config: KernelConfig | None = None,
        secrets: Mapping[str, str] | None = None,
        workspace_root: str | None = None,
        tool_executor_factory: Callable[[Any], Any] | None = None,
        now: Callable[[], datetime] | None = None,
        approval_ttl_seconds: float = 600.0,
        tools: Sequence[Mapping[str, Any]] = (),
        audit: AuditLog | None = None,
        metrics: Metrics | None = None,
        spend_guard: SpendGuard | None = None,
        runs: RunRecorder | None = None,
        entitlements: EntitlementStore | None = None,
        billing: BillingSink | None = None,
        scrub_values: Sequence[str] = (),
        tool_projection: ToolProjection | None = None,
        qualification_history_limits: bool = False,
    ):
        self.store = store
        self.bus = EventBus()
        self._now = now or (lambda: datetime.now(timezone.utc))
        # P5: the plan store and terminal billing hook. The owner default is an
        # explicit unlimited plan; a configured plan can still deny or exhaust.
        self.entitlements = entitlements or StaticEntitlementStore.from_env()
        self.billing = billing or CountingBillingSink()
        self._runs = runs or RunRecorder(
            store, now=self._now, billing=self.billing
        )
        if runs is not None and billing is not None:
            runs.attach_billing(billing)
        self.approvals = approvals or ApprovalStore()
        self.artifacts = _ScopedArtifacts(
            artifacts
            or ArtifactRegistry(
                store,
                store.path.parent / "artifacts",
                now=lambda: iso_now(self._now()),
                workspace_root=workspace_root,
            ),
            store,
        )
        self._provider = provider
        self._registry = registry
        self._usage_store = usage_store
        self._audit = audit
        self._metrics = metrics or get_metrics()
        self._spend = spend_guard
        self._budget = budget or TurnBudget()
        # One authoritative config for this service: the model, pricing, and
        # provider wiring all come from it rather than a fresh KernelConfig().
        self._config = config or KernelConfig.from_env()
        self._model = model or self._config.primary_model
        self._secrets = dict(secrets or {})
        # ``secrets`` also supplies skills (by declared name); ``scrub_values``
        # are redaction-only, e.g. tenant-secrets-file values that no skill
        # receives but that must still never land in a chat record.
        self._secret_values = tuple(
            dict.fromkeys(
                value
                for value in (*self._secrets.values(), *scrub_values)
                if isinstance(value, str) and len(value) >= _MIN_SECRET_VALUE_CHARS
            )
        )
        self._workspace_root = workspace_root
        self._tool_executor_factory = tool_executor_factory
        # One projector, constructed here in the real ChatService path so a
        # Hosted turn can never hand the loop an uncurated envelope. It is
        # handed to AgentLoop and nowhere else: the loop is the single
        # projection boundary for each recipient, and the events this layer
        # persists already carry its output. Calling it again in the service
        # would project twice and could fail after the loop had succeeded.
        self._tool_projection = tool_projection or ToolProjection(
            secrets=self._secret_values
        )
        self._approval_ttl = float(approval_ttl_seconds)
        self._tools = list(tools)
        # A future supervisor composition may enable this; nothing in the
        # server, launcher, config, or model alias activates it in this slice.
        self._qualification_history_limits = qualification_history_limits
        #: Names the model was actually offered. Anything else in a tool-call
        #: event is model-authored and is bucketed as ``unknown`` for every
        #: observability sink.
        self._offered_tools = frozenset(
            name for name in (_declared_tool_name(spec) for spec in self._tools) if name
        )
        self._tasks: dict[str, asyncio.Task[Any]] = {}
        self._cancel: dict[str, CancelToken] = {}
        self._done: dict[str, asyncio.Event] = {}
        self._waiters: dict[str, asyncio.Event] = {}
        self._waiter_loops: dict[str, asyncio.AbstractEventLoop] = {}
        self._waiting_approval: dict[str, str] = {}
        self._live_blocks: dict[str, list[dict[str, Any]]] = {}
        # Serialize token commits and approval projections through the live
        # alias. Acquire before entering the store; never hold across an await
        # or while emitting notifications.
        self._projection_lock = threading.RLock()
        # Serialize Stop against the approval's final cancel-check + consume.
        # Whichever acquires this lock first defines whether execution began.
        self._approval_lock = threading.RLock()
        self._closing = False

    # -- configured value ingress ------------------------------------------

    def contains_known_value(self, text: object) -> bool:
        """Whether ``text`` carries one of this service's configured values.

        The only values considered are the exact strings captured at
        construction from ``secrets`` and ``scrub_values`` under the existing
        ``_MIN_SECRET_VALUE_CHARS`` minimum. This predicate itself is an
        unbounded substring check over its input; ingress callers must bound
        text through ``_known_value_in_text`` before using it. It is not
        arbitrary secret detection: a rotated, differently-encoded, or
        never-configured credential is outside its contract. It returns only a
        bool and never returns, formats, or logs a value.
        """

        if not isinstance(text, str) or not text:
            return False
        return any(value in text for value in self._secret_values)

    def _known_value_in_text(self, text: object) -> bool:
        """Scan the bounded original and trimmed forms of ingress text.

        The original form is searched only up to the existing text limit, and
        the trimmed form only when it is itself within that limit. An oversized
        body is therefore never fed to an unbounded substring search. A new
        send rejects it through the existing length rule, and a duplicate never
        echoes that raw form (only the separately scanned stored replay).
        """

        if not isinstance(text, str) or not text:
            return False
        if len(text) <= _MAX_TEXT_CHARS and self.contains_known_value(text):
            return True
        trimmed = text.strip()
        return len(trimmed) <= _MAX_TEXT_CHARS and self.contains_known_value(trimmed)

    def _refuse_invalid_text(self) -> None:
        """Refuse an unsafe, out-of-scope, or unbounded ingress text.

        The fixed copy never names a configured value, a stored reference, a
        match source, or an offset. The code is the existing
        ``invalid_message`` field so callers keep one user-fixable shape.
        """

        raise ChatError(
            "invalid_message",
            status=400,
            message="This message cannot be sent.",
            user_fixable=True,
            field="/text",
        )

    # -- audit -------------------------------------------------------------

    @staticmethod
    def _ctx(tenant: TenantContext | str | None = None) -> TenantContext:
        """The tenant this call is acting for (explicit, else request-bound)."""

        return tenant_for(tenant)

    def _record_audit(
        self,
        event: str,
        *,
        tenant_id: str | None = None,
        **fields: Any,
    ) -> None:
        """Audit without ever failing a turn: accounting is not traffic.

        Every row names the tenant that acted. A caller passes it explicitly;
        the bound request context is the fallback, and the owner default is
        last, so a new call site cannot silently omit the label.
        """

        if self._audit is None:
            return
        if tenant_id is None:
            tenant_id = current_tenant().tenant_id
        try:
            self._audit.record(event, tenant_id=tenant_id, **fields)
        except Exception:  # noqa: BLE001 - a full disk must not end a turn
            return

    # -- entitlement gate --------------------------------------------------

    def decide_entitlement(
        self,
        tenant: TenantContext | str | None = None,
        *,
        task_type: str = "chat",
        surface: str | None = None,
    ) -> EntitlementDecision:
        """Ask the plan store for this request's total decision.

        Any store fault becomes ``internal_error``: a missing decision is not an
        allow (contract §4), and the frozen code never carries a raw exception
        message. The allowed/denied check is counted with fixed labels only.
        """

        context = self._ctx(tenant)
        try:
            decision = self.entitlements.decide(
                tenant_id=context.tenant_id,
                task_type=task_type,
                actor_id=context.actor_id,
                role=context.role,
                surface=surface or context.surface,
            )
        except Exception:  # noqa: BLE001 - a missing decision fails closed
            raise ChatError(
                "internal_error",
                status=500,
                message="The plan check failed, so the request was refused.",
            ) from None
        if not isinstance(decision, EntitlementDecision) or not decision.code:
            raise ChatError(
                "internal_error",
                status=500,
                message="The plan check returned no decision, so the request was refused.",
            )
        try:
            self._metrics.inc_entitlement_check(decision.decision, decision.code)
        except Exception:  # noqa: BLE001 - a metric must not block a decision
            pass
        return decision

    def authorize_entitlement(
        self,
        tenant: TenantContext | str | None = None,
        *,
        task_type: str = "chat",
        surface: str | None = None,
    ) -> EntitlementDecision:
        """The entitlement gate itself: allow, or raise the frozen code."""

        decision = self.decide_entitlement(
            tenant, task_type=task_type, surface=surface
        )
        if decision.allowed:
            return decision
        code = (
            decision.code
            if decision.code in {"entitlement_denied", "entitlement_exhausted"}
            else "entitlement_denied"
        )
        if code == "entitlement_exhausted":
            message = (
                "The plan's limit for this window is reached. New work resumes "
                "when the window resets."
            )
            status = 429
        else:
            message = "This task type is not available on the current plan."
            status = 403
        raise ChatError(
            code,
            status=status,
            message=message,
            retryable=False,
            details={
                "plan_id": decision.plan_id,
                "limit": decision.limit,
                "window": decision.window,
            },
        )

    # -- spend guardrail ---------------------------------------------------

    def refresh_spend_metrics(self, now: datetime | None = None) -> SpendState | None:
        """Publish the persisted spend totals so a scrape sees them at boot."""

        if self._spend is None:
            return None
        state = self._spend.evaluate(now)
        for window in state.windows:
            self._metrics.observe_spend(
                window.name,
                used_usd=window.used_usd,
                limit_usd=window.limit_usd,
                ratio=window.ratio,
                unknown_price_records=window.unknown_price_records,
            )
        return state

    def publish_spend_metrics(self, now: datetime | None = None) -> SpendState | None:
        """Republish the spend gauges without ever failing the caller's work.

        A settling turn must finish even if its accounting cannot be read; the
        next gate and the next scrape retry from the persisted records.
        """

        try:
            return self.refresh_spend_metrics(now)
        except Exception:  # noqa: BLE001 - accounting is not traffic
            return None

    def _refuse_if_over_spend(
        self, *, action: str, tenant: TenantContext | str | None = None
    ) -> None:
        """Gate a new turn on the persisted day/month spend.

        Runs before a turn row or message exists, so a refused request leaves
        the thread exactly as it was and no provider call is made. The 80%
        warning is emitted once per window: the marker is persisted by the
        guard, so a restart inside the same window does not repeat it.
        """

        if self._spend is None:
            return
        context = self._ctx(tenant)
        state = self.refresh_spend_metrics()
        if state is None:  # pragma: no cover - only when no guard is wired
            return
        request_id = current_request_id()
        if state.warnings:
            for name in state.warnings:
                window = state.day if name == "day" else state.month
                self._metrics.inc_spend_warning(name)
                log(
                    "spend_cap_warning",
                    request_id=request_id,
                    window=name,
                    used_usd=round(window.used_usd, 8),
                    limit_usd=window.limit_usd,
                    ratio=None if window.ratio is None else round(window.ratio, 6),
                    status="warning",
                )
                self._record_audit(
                    "spend_cap_warning",
                    tenant_id=context.tenant_id,
                    request_id=request_id,
                    outcome="warning",
                    extra={
                        "window": name,
                        "used_usd": round(window.used_usd, 8),
                        "limit_usd": window.limit_usd,
                    },
                )
            self._spend.mark_warned(state)
        if not state.blocked:
            return
        window_name = state.block_window or "month"
        payload = state_payload(state)
        self._metrics.inc_spend_blocked(window_name)
        log(
            "spend_cap_blocked",
            request_id=request_id,
            window=window_name,
            reason=state.block_reason,
            used_usd=round(
                (state.day if window_name == "day" else state.month).used_usd, 8
            ),
            limit_usd=(
                state.day if window_name == "day" else state.month
            ).limit_usd,
            status="blocked",
        )
        self._record_audit(
            "spend_cap_blocked",
            tenant_id=context.tenant_id,
            request_id=request_id,
            outcome="blocked",
            extra={
                "action": action,
                "window": window_name,
                "reason": state.block_reason,
                "unknown_price_mode": state.unknown_price_mode,
                "windows": payload["windows"],
            },
        )
        if state.block_reason == "unknown_price":
            message = (
                "Spending can't be measured for this period, so new messages "
                "are paused."
            )
        elif state.block_reason == "usage_unavailable":
            message = (
                "Spending can't be checked right now, so new messages are paused."
            )
        else:
            message = (
                "The spending limit for this period is reached. New messages "
                "resume when the limit resets."
            )
        raise ChatError(
            "spend_cap_reached",
            status=402,
            message=message,
            retryable=False,
            details={
                "window": window_name,
                "reason": state.block_reason,
                "unknown_price_mode": state.unknown_price_mode,
                "unknown_price_usd": state.unknown_price_usd,
                "windows": payload["windows"],
            },
        )

    # -- observability labels ---------------------------------------------

    def _observable_tool(self, name: Any) -> str:
        """The tool name as logs, audit, and metric labels may carry it.

        Tool-call names come from the model, not from the operator. A name that
        was not offered collapses to one fixed bucket so a crafted or mistyped
        name cannot mint a new metric series, and every value is length-capped
        before it is written anywhere. A service built without model-facing
        specs therefore labels every call ``unknown``: it cannot verify one.
        """

        if isinstance(name, str) and name in self._offered_tools:
            return _shorten(name, _MAX_TOOL_NAME_CHARS)
        return _UNKNOWN_TOOL

    def _owner_tool_name(self, name: Any) -> str:
        """The tool name the owner read model and card may display.

        This is the same bounded observable bucket as telemetry, with one
        addition: the fixed built-in identities in :data:`BUILTIN_TOOLS` are
        known from code, so a service built without model-facing specs (the
        tests and the local direct path) can still label a shipped tool's card.
        Any other value is model-authored text and becomes ``unknown``. The
        execution identity is ``call_id``, which is never rewritten; the raw
        name stays paired with that id only in the provider transcript.
        """

        if type(name) is str and (
            name in self._offered_tools or name in BUILTIN_TOOLS
        ):
            return _shorten(name, _MAX_TOOL_NAME_CHARS)
        return _UNKNOWN_TOOL

    # -- threads -----------------------------------------------------------

    def create_thread(
        self, title: str | None = None, *, tenant: TenantContext | str | None = None
    ) -> dict[str, Any]:
        context = self._ctx(tenant)
        source = "user" if title and title.strip() else "auto"
        return self.store.create_thread(
            title=(title or "").strip() or "New chat",
            title_source=source,
            tenant_id=context.tenant_id,
        )

    def list_threads(
        self,
        *,
        limit: int = 50,
        cursor: str | None = None,
        tenant: TenantContext | str | None = None,
    ) -> tuple[list[dict[str, Any]], str | None]:
        context = self._ctx(tenant)
        return self.store.list_threads(
            limit=limit, cursor=cursor, tenant_id=context.tenant_id
        )

    def get_thread(
        self,
        thread_id: str,
        *,
        limit: int = 50,
        before: str | None = None,
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        context = self._ctx(tenant)
        thread, messages, last_seq, has_more = self.store.snapshot(
            thread_id,
            limit=limit,
            before=before,
            tenant_id=context.tenant_id,
        )
        if thread is None:
            raise ChatError("unknown_thread", status=404)
        return {
            "thread": thread,
            "messages": messages,
            "last_seq": last_seq,
            "has_more": has_more,
        }

    def rename_thread(
        self,
        thread_id: str,
        title: str,
        *,
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        context = self._ctx(tenant)
        clean = title.strip() if isinstance(title, str) else ""
        if not 1 <= len(clean) <= 80:
            raise ChatError(
                "invalid_title",
                status=400,
                message="A thread title is 1-80 characters.",
                user_fixable=True,
                field="/title",
            )
        thread = self.store.rename_thread(
            thread_id, clean, tenant_id=context.tenant_id
        )
        if thread is None:
            raise ChatError("unknown_thread", status=404)
        self._emit(
            thread_id,
            "thread_updated",
            {
                "title": thread["title"],
                "title_source": thread["title_source"],
                "updated_at": thread["updated_at"],
            },
        )
        return thread

    async def delete_thread(
        self, thread_id: str, *, tenant: TenantContext | str | None = None
    ) -> dict[str, Any]:
        context = self._ctx(tenant)
        thread = self.store.get_thread(thread_id, tenant_id=context.tenant_id)
        if thread is None:
            raise ChatError("unknown_thread", status=404)
        active = thread.get("active_turn_id")
        if active:
            task = self._tasks.get(active)
            try:
                await self.stop(active, tenant=context)
                if task is not None:
                    await self.wait_for_turn(active, timeout=2.0)
            except (ChatError, asyncio.TimeoutError):
                pass
            # Never purge under a live turn: its finalize step appends events
            # and updates rows that no longer exist, which would leave orphans
            # behind every successful delete.
            current = self.store.get_turn(active)
            if current is not None and current["state"] in LIVE_TURN_STATES:
                if task is not None and not task.done():
                    raise ChatError(
                        "turn_in_progress",
                        status=409,
                        message="The turn is still settling; retry the delete.",
                        details={"active_turn_id": active},
                    )
                # No live task: the turn is a leftover from a crash or a Stop
                # that never resumed. Settle it the way boot recovery does, so
                # a dead turn cannot make its thread undeletable.
                self.recover_interrupted(tenant=context)
        try:
            result = self.store.purge_thread(
                thread_id,
                on_artifacts=self.artifacts.purge,
                tenant_id=context.tenant_id,
            )
        except ThreadBusyError as exc:
            # The store re-checks inside the delete transaction. Reaching this
            # means a turn became live after the settle above (a retry or a
            # concurrent send); nothing was deleted.
            raise ChatError(
                "turn_in_progress",
                status=409,
                message="The turn is still settling; retry the delete.",
                details={"active_turn_id": exc.turn_ids[0]},
            ) from None
        self.bus.close(thread_id)
        return {"ok": True, **result}

    # -- turns -------------------------------------------------------------

    async def send(
        self,
        thread_id: str,
        *,
        text: str,
        client_turn_id: str | None = None,
        attachment_handles: Sequence[str] = (),
        tenant: TenantContext | str | None = None,
        surface: str | None = None,
        task_type: str | None = None,
    ) -> tuple[dict[str, Any], bool]:
        """Accept a user message and start a turn. Returns ``(payload, created)``.

        ``surface``/``task_type`` let a non-interactive caller (the proactive
        runner) label its run without inventing a second send path. They are
        absent from every existing call site and default to the bound tenant's
        surface and ``chat``.
        """

        context = self._ctx(tenant)
        run_surface = surface if surface in SURFACES else context.surface
        run_task_type = task_type or "chat"
        thread = self.store.get_thread(thread_id, tenant_id=context.tenant_id)
        if thread is None:
            raise ChatError("unknown_thread", status=404)

        if client_turn_id:
            # The turn lookup is scoped to this live thread and tenant. The
            # referenced user message is read through the scoped reader below,
            # so a forged or legacy turn reference cannot select foreign
            # content even though the turn id itself is globally unique.
            existing = self.store.find_turn_by_client_id(
                thread_id, client_turn_id, tenant_id=context.tenant_id
            )
            if existing is not None:
                # The incoming body is client-controlled. Scan only its
                # bounded original/trimmed forms: an oversized raw duplicate
                # body is not scanned in full and is intentionally ignored
                # when a valid stored replay exists, because it is never
                # echoed or persisted. The authoritative stored text below is
                # what may be returned, and it is bounded and scanned
                # separately.
                if self._known_value_in_text(text):
                    self._refuse_invalid_text()
                stored = self.store.get_original_user_message(
                    existing["user_message_id"],
                    thread_id,
                    tenant_id=context.tenant_id,
                    turn_id=existing["id"],
                )
                if stored is None:
                    # A missing, foreign, wrong-role, or wrong-turn reference
                    # was never an accepted user message in this live scope.
                    # Fail closed instead of echoing the caller's text as a
                    # successful replay.
                    self._refuse_invalid_text()
                accepted = _message_text(stored)
                # Never echo a corrupt, empty, or oversize stored row: its
                # text may predate the current persistence bounds.
                if not 1 <= len(accepted) <= _MAX_TEXT_CHARS:
                    self._refuse_invalid_text()
                if self._known_value_in_text(accepted):
                    self._refuse_invalid_text()
                run = self.store.get_run_by_turn(
                    existing["id"], tenant_id=context.tenant_id
                )
                return (
                    self._send_payload(
                        existing,
                        accepted,
                        idempotent=True,
                        run_id=str(run["run_id"]) if run is not None else None,
                    ),
                    False,
                )

        message = text.strip() if isinstance(text, str) else ""
        if not 1 <= len(message) <= _MAX_TEXT_CHARS:
            raise ChatError(
                "invalid_message",
                status=400,
                message=f"A message is 1-{_MAX_TEXT_CHARS} characters after trimming.",
                user_fixable=True,
                field="/text",
            )
        handles = list(attachment_handles or ())
        if len(handles) > _MAX_ATTACHMENTS:
            raise ChatError(
                "invalid_message",
                status=400,
                message=f"At most {_MAX_ATTACHMENTS} attachments per message.",
                user_fixable=True,
                field="/attachment_handles",
            )
        attachment_cards = []
        for handle in handles:
            if not isinstance(handle, str) or not HANDLE_RE.match(handle):
                raise ChatError(
                    "invalid_message",
                    status=400,
                    message="An attachment handle is not valid.",
                    user_fixable=True,
                    field="/attachment_handles",
                )
            try:
                meta = self.artifacts.get(
                    handle, thread_id=thread_id, tenant=context
                )
            except ArtifactError:
                raise ChatError(
                    "invalid_message",
                    status=400,
                    message="An attachment is no longer available.",
                    user_fixable=True,
                    field="/attachment_handles",
                ) from None
            attachment_cards.append(meta)

        if thread.get("active_turn_id"):
            raise ChatError(
                "turn_in_progress",
                status=409,
                details={"active_turn_id": thread["active_turn_id"]},
            )

        # Gate order: tenant is resolved above; entitlement runs before spend,
        # so a denied plan never reaches the spend guard or the provider.
        entitlement = self.authorize_entitlement(
            context, task_type=run_task_type, surface=run_surface
        )

        # Before a turn or a message exists: a capped request leaves the
        # thread untouched and never reaches the provider.
        self._refuse_if_over_spend(action="send", tenant=context)

        # Run the configured-value gate after the existing length, attachment,
        # active-turn, entitlement, and spend gates so their observable
        # behavior is unchanged, but before any message, turn, run, title, or
        # provider work exists.
        if self._known_value_in_text(text):
            self._refuse_invalid_text()

        turn_id = new_id("turn")
        user_id = new_id("msg")
        assistant_id = new_id("msg")
        user_blocks: list[dict[str, Any]] = [
            _attachment_block(meta, thread_id) for meta in attachment_cards
        ]
        user_blocks.append({"type": "text", "text": message})

        with self.store.transaction():
            for meta in attachment_cards:
                if meta.get("thread_id") is None:
                    self.artifacts.claim(meta["handle"], thread_id, tenant=context)
            self.store.create_message(
                thread_id=thread_id,
                turn_id=turn_id,
                role="user",
                status="pending",
                blocks=user_blocks,
                message_id=user_id,
            )
            self.store.create_message(
                thread_id=thread_id,
                turn_id=turn_id,
                role="assistant",
                status="streaming",
                blocks=[],
                message_id=assistant_id,
            )
            turn = self.store.create_turn(
                thread_id=thread_id,
                user_message_id=user_id,
                assistant_message_id=assistant_id,
                client_turn_id=client_turn_id,
                budget=self._budget_dict(),
                turn_id=turn_id,
            )
            # P3-1: the run is created with the turn in one transaction, so a
            # replay either sees both or neither. The idempotency key is the
            # client turn id; a replay returns this same run.
            run = self._runs.create(
                tenant_id=context.tenant_id,
                thread_id=thread_id,
                turn_id=turn_id,
                surface=run_surface,
                task_type=run_task_type,
                model=self._model,
                provider=self._config.provider,
                idempotency_key=client_turn_id,
                plan=entitlement.limits,
            )
            self.store.update_turn(turn_id, state="queued")
            self._emit(
                thread_id,
                "message_created",
                {"turn_id": turn_id, "message": self.store.get_message(user_id)},
            )
            self._emit(
                thread_id,
                "message_created",
                {"turn_id": turn_id, "message": self.store.get_message(assistant_id)},
            )
            thread_record = self.store.get_thread(
                thread_id, tenant_id=context.tenant_id
            )
            if thread_record and thread_record["title_source"] == "auto":
                title = " ".join(message.split())[:60]
                if thread_record["message_count"] <= 2 and title:
                    if self.store.set_auto_title(
                        thread_id, title, tenant_id=context.tenant_id
                    ):
                        updated = self.store.get_thread(
                            thread_id, tenant_id=context.tenant_id
                        )
                        self._emit(
                            thread_id,
                            "thread_updated",
                            {
                                "title": updated["title"],
                                "title_source": updated["title_source"],
                                "updated_at": updated["updated_at"],
                            },
                        )
            self.store.touch_thread(thread_id, tenant_id=context.tenant_id)

        # Publish only after the transaction commits: a tailing stream that
        # wakes early re-reads the log and waits for the next signal.
        self.bus.publish(thread_id)
        self._done[turn_id] = asyncio.Event()
        self._cancel[turn_id] = CancelToken()
        task = asyncio.create_task(
            self._run_turn(turn_id, message, context, run_id=run.run_id)
        )
        self._tasks[turn_id] = task
        task.add_done_callback(lambda finished: self._consume_task_error(finished))
        return (
            self._send_payload(turn, message, idempotent=False, run_id=run.run_id),
            True,
        )

    def _send_payload(
        self,
        turn: Mapping[str, Any],
        text: str,
        *,
        idempotent: bool,
        run_id: str | None = None,
    ) -> dict[str, Any]:
        payload = {
            "turn_id": turn["id"],
            "user_message_id": turn["user_message_id"],
            "assistant_message_id": turn["assistant_message_id"],
            "stream_started": True,
            "text": text.strip() if isinstance(text, str) else text,
            "idempotent": idempotent,
        }
        if run_id is not None:
            payload["run_id"] = run_id
        return payload

    async def stop(
        self, turn_id: str, *, tenant: TenantContext | str | None = None
    ) -> dict[str, Any]:
        context = self._ctx(tenant)
        turn = self.store.get_turn(turn_id)
        if turn is None:
            raise ChatError("unknown_turn", status=404)
        if self.store.get_thread(
            turn["thread_id"], tenant_id=context.tenant_id
        ) is None:
            # A turn id from another tenant is an unknown turn, not a 403 that
            # would confirm the id exists.
            raise ChatError("unknown_turn", status=404)
        if turn["state"] not in {"queued", "running", "stopping"}:
            raise ChatError("turn_not_running", status=409)
        token = self._cancel.get(turn_id)
        if token is not None:
            with self._approval_lock:
                token.cancel()
        task = self._tasks.get(turn_id)
        if task is not None and not task.done():
            self._arm_hard_cancel(turn_id, task)
        self.store.update_turn(turn_id, state="stopping")
        # P3-1: ``stopping`` is not terminal; the run still settles once as
        # ``cancelled`` (client Stop) or ``interrupted`` (shutdown).
        self._transition_run_for_turn(
            turn_id, context.tenant_id, RunStatus.STOPPING
        )
        return {"turn_id": turn_id, "status": "stopping"}

    def _arm_hard_cancel(
        self,
        turn_id: str,
        task: "asyncio.Task[Any]",
        attempt: int = 0,
    ) -> None:
        """Cancel a turn that ignores the cooperative token — but never mid-approval.

        A hard cancel while the approval hook awaits a human can lose the
        decision: the turn unwinds and the card stays ``approved`` with no
        waiter left to consume it. The approval wait watches the token itself,
        so the hammer is deferred for as long as one is in flight.
        """

        loop = asyncio.get_running_loop()

        def fire() -> None:
            if task.done():
                return
            if self._waiting_approval.get(turn_id):
                if attempt < _HARD_CANCEL_ATTEMPTS:
                    loop.call_later(
                        _HARD_CANCEL_RETRY,
                        lambda: self._arm_hard_cancel(turn_id, task, attempt + 1),
                    )
                return
            task.cancel()

        loop.call_later(_HARD_CANCEL_DELAY, fire)

    async def retry(
        self, turn_id: str, *, tenant: TenantContext | str | None = None
    ) -> dict[str, Any]:
        context = self._ctx(tenant)
        turn = self.store.get_turn(turn_id)
        if turn is None:
            raise ChatError("unknown_turn", status=404)
        thread_id = turn["thread_id"]
        if self.store.get_thread(thread_id, tenant_id=context.tenant_id) is None:
            raise ChatError("unknown_turn", status=404)
        latest = self.store.latest_turn(thread_id)
        if latest is None or latest["id"] != turn_id:
            raise ChatError("not_latest_turn", status=409)
        if (
            turn["state"] != "finished"
            or MESSAGE_STATUS_BY_REASON.get(turn["reason"])
            not in _RETRYABLE_MESSAGE_STATUSES
        ):
            raise ChatError("turn_not_retryable", status=409)

        # A retry legitimately reuses the original user message, so the
        # scoped reader verifies that the message is a user row in this live
        # thread and is bound as its own original turn's user message.
        user_message = self.store.get_original_user_message(
            turn["user_message_id"],
            thread_id,
            tenant_id=context.tenant_id,
        )
        if user_message is None:
            # A missing, foreign, wrong-role, or wrong-turn reference was
            # never an accepted question for this thread. Fail closed rather
            # than replaying caller-controlled text.
            self._refuse_invalid_text()
        text = _message_text(user_message)
        # A retry replays the original stored question, so that exact text is
        # the last untrusted boundary before a new turn, run, and provider
        # request. Refuse it before any new persistence.
        if not 1 <= len(text) <= _MAX_TEXT_CHARS or self._known_value_in_text(text):
            self._refuse_invalid_text()
        previous_run = self.store.get_run_by_turn(
            turn_id, tenant_id=context.tenant_id
        )
        retry_task_type = (
            str(previous_run["task_type"]) if previous_run is not None else "chat"
        )
        retry_surface = (
            str(previous_run["surface"])
            if previous_run is not None
            else context.surface
        )
        # A retry is new work: it passes the entitlement gate before the spend
        # gate, and a denial leaves the old turn exactly as it was.
        entitlement = self.authorize_entitlement(
            context, task_type=retry_task_type, surface=retry_surface
        )
        # A retry opens a new turn, so it is a new spend decision too.
        self._refuse_if_over_spend(action="retry", tenant=context)
        # A retry never duplicates the user message: it opens a new assistant
        # message and a new turn over the same question (§5.4).
        thread_id = turn["thread_id"]
        new_turn_id = new_id("turn")
        assistant_id = new_id("msg")
        with self.store.transaction():
            self.store.create_message(
                thread_id=thread_id,
                turn_id=new_turn_id,
                role="assistant",
                status="streaming",
                blocks=[],
                message_id=assistant_id,
            )
            self.store.create_turn(
                thread_id=thread_id,
                user_message_id=turn["user_message_id"],
                assistant_message_id=assistant_id,
                client_turn_id=None,
                budget=self._budget_dict(),
                retry_of=turn_id,
                turn_id=new_turn_id,
            )
            # P3-1: a retry is new work, so it opens a new run. ``retry_of``
            # points at the run it replaces, not at the turn.
            run = self._runs.create(
                tenant_id=context.tenant_id,
                thread_id=thread_id,
                turn_id=new_turn_id,
                surface=retry_surface,
                task_type=retry_task_type,
                model=self._model,
                provider=self._config.provider,
                retry_of=(
                    str(previous_run["run_id"])
                    if previous_run is not None
                    else None
                ),
                plan=entitlement.limits,
            )
            self.store.update_turn(new_turn_id, state="queued")
            self.store.update_message(
                turn["assistant_message_id"], superseded_by=new_turn_id
            )
            self._emit(
                thread_id,
                "message_created",
                {
                    "turn_id": new_turn_id,
                    "message": self.store.get_message(assistant_id),
                },
            )
            self.store.touch_thread(thread_id, tenant_id=context.tenant_id)

        self.bus.publish(thread_id)
        self._done[new_turn_id] = asyncio.Event()
        self._cancel[new_turn_id] = CancelToken()
        task = asyncio.create_task(
            self._run_turn(new_turn_id, text, context, run_id=run.run_id)
        )
        self._tasks[new_turn_id] = task
        task.add_done_callback(lambda finished: self._consume_task_error(finished))
        return {
            "turn_id": new_turn_id,
            "retry_of": turn_id,
            "run_id": run.run_id,
            "retry_of_run": run.retry_of,
        }

    async def wait_for_turn(self, turn_id: str, timeout: float = 10.0) -> None:
        event = self._done.get(turn_id)
        if event is None:
            return
        await asyncio.wait_for(event.wait(), timeout=timeout)

    # -- shutdown ----------------------------------------------------------

    async def aclose(self, *, timeout: float = 10.0) -> None:
        """Cancel in-flight turns and settle them as ``interrupted`` (§10.4).

        The server calls this on shutdown *before* the API loop and the store
        are closed, so a turn that was streaming when ``SIGTERM`` arrived ends
        with ``reason: "interrupted"`` — the same outcome boot recovery
        produces — instead of being destroyed mid-flight or reported as a
        client-requested ``cancelled``. The flag is set first because a hard
        cancel only lands in :meth:`_run_turn` once it fires.

        Cancellation is awaited, never fire-and-forget: a task left pending
        when the loop closes is exactly the "Task was destroyed" warning this
        exists to prevent.
        """

        self._closing = True
        tasks = [task for task in self._tasks.values() if not task.done()]
        for token in self._cancel.values():
            token.cancel()
        for task in tasks:
            task.cancel()
        if tasks:
            _done, pending = await asyncio.wait(tasks, timeout=timeout)
            for task in pending:  # pragma: no cover - finalize is synchronous
                task.cancel()
        # Safety net for a turn marked ``running`` with no live task: close it
        # exactly as boot recovery would. Live tasks are skipped by the method
        # itself, so this never double-settles a turn.
        self.recover_interrupted()

    # -- turn runner -------------------------------------------------------

    def _turn_provenance(
        self,
        context: TenantContext,
        turn_id: str,
        run_id: str | None,
    ) -> tuple[bool, bool]:
        """Return ``(scheduled, approvals_denied)`` for one turn.

        The authoritative source is the tenant-scoped run row for *this* turn.
        The ``run_id`` supplied by ``_run_turn`` is internal narration, not a
        selector: a stale or mismatched id must not hide this turn's scheduler
        labels, nor turn an interactive turn into scheduled work.

        The live proactive path labels both its tenant actor (``schedule``) and
        its surface (``scheduler``), so either is trusted before any lookup. A
        retry is started by an interactive caller but inherits the retried
        run's ``surface``/``task_type``, which the by-turn row recovers.

        A run-backed turn with no authoritative scoped row fails its approvals
        closed. The prompt itself still runs, and direct no-run seams (where
        ``_run_turn`` was not given a run id and no row exists) keep their
        existing behavior.
        """

        if (
            context.surface == _SCHEDULER_SURFACE
            or context.actor_id == _SCHEDULE_ACTOR
        ):
            return True, False
        run = self.store.get_run_by_turn(turn_id, tenant_id=context.tenant_id)
        if run is not None:
            scheduled = (
                str(run.get("surface") or "") == _SCHEDULER_SURFACE
                or str(run.get("task_type") or "") == _SCHEDULED_TASK_TYPE
            )
            return scheduled, False
        return False, run_id is not None

    async def _run_turn(
        self,
        turn_id: str,
        text: str,
        tenant: TenantContext | None = None,
        *,
        run_id: str | None = None,
    ) -> None:
        context = self._ctx(tenant)
        turn = self.store.get_turn(turn_id)
        if turn is None:  # pragma: no cover - internal invariant
            return
        scheduled, approvals_denied = self._turn_provenance(
            context, turn_id, run_id
        )
        state = _TurnState(
            turn=turn,
            thread_id=turn["thread_id"],
            user_id=turn["user_message_id"],
            assistant_id=turn["assistant_message_id"],
            model=self._model,
            tenant=context,
            run_id=run_id,
            scheduled=scheduled,
            approvals_denied=approvals_denied,
        )
        state.started_mono = time.monotonic()
        with self._projection_lock:
            self._live_blocks[state.assistant_id] = state.blocks
        self.store.update_turn(turn_id, state="running", started_at=iso_now(self._now()))
        self._transition_run(state, RunStatus.RUNNING)
        self.store.update_message(state.user_id, status="complete")
        try:
            # Defense in depth: every send/retry path already refuses unsafe
            # text before persistence, but a direct caller must not hand the
            # loop a non-string, empty, oversize, or configured-value text.
            # This is the authoritative 1.._MAX_TEXT_CHARS boundary and runs
            # before history, provider construction, or ``AgentLoop`` use. The
            # turn settles through the normal error path so cleanup happens.
            if (
                not isinstance(text, str)
                or not 1 <= len(text) <= _MAX_TEXT_CHARS
                or self._known_value_in_text(text)
            ):
                self._emit_error(
                    state,
                    "invalid_message",
                    retryable=False,
                    details=None,
                    step=0,
                )
                self._finalize(
                    state, "error", duration_ms=0, error_code="invalid_message"
                )
                return

            if self._provider is None:
                self._emit_error(
                    state,
                    "missing_api_key",
                    retryable=False,
                    details=None,
                    step=0,
                )
                self._finalize(state, "error", duration_ms=0)
                return

            approval_hook = self._approval_hook(state)
            executor = self._make_executor(
                approval_hook,
                turn_id=turn_id,
                thread_id=state.thread_id,
                tenant=state.tenant,
            )
            # Model text is filtered with the same configured exact values the
            # service already uses for ingress and tool projection. There is no
            # new source, environment key, or copy: no values means no factory,
            # so the loop keeps its raw direct-caller behavior. The loop calls
            # the factory once per turn, before its first provider request, and
            # refuses the turn if the trusted set is unsupported.
            text_filter_factory = (
                (lambda: ConfiguredTextFilter(self._secret_values))
                if self._secret_values
                else None
            )
            loop = AgentLoop(
                provider=self._provider,
                config=self._config,
                tool_executor=executor,
                tool_projector=self._tool_projection,
                text_filter_factory=text_filter_factory,
                budget=self._budget,
                usage_store=self._usage_store,
                model=self._model,
                now_fn=self._now,
            )
            token = self._cancel.get(turn_id)
            # The model sees the bounded suffix of this thread's completed
            # pairs, then exactly one copy of the current user text.
            messages = self._history_messages(state)
            messages.append({"role": "user", "content": text})
            if (
                self._qualification_history_limits
                and not self._qualification_request_fits(messages)
            ):
                # The fixed error copy and ``details=None`` keep the refused
                # text out of diagnostics. The turn settles through the same
                # non-retryable path as the existing ingress-length refusal.
                self._emit_error(
                    state,
                    "invalid_message",
                    retryable=False,
                    details=None,
                    step=0,
                )
                self._finalize(
                    state, "error", duration_ms=0, error_code="invalid_message"
                )
                return
            # ``aclosing`` makes the ``break`` below close the generator here,
            # in this task and request context, so the loop's cancelled-usage
            # record is written now instead of by the asyncgen finalizer later.
            async with contextlib.aclosing(
                loop.run_turn(
                    messages,
                    tools=self._tools,
                    turn_id=turn_id,
                    session_id=state.thread_id,
                    model=self._model,
                    cancel=token,
                )
            ) as kernel_events:
                async for event in kernel_events:
                    if self.store.get_thread(
                        state.thread_id, tenant_id=state.tenant.tenant_id
                    ) is None:
                        break
                    self._handle_kernel_event(state, event)
            if not state.finished:
                self._finalize(
                    state,
                    "error",
                    duration_ms=self._elapsed(state),
                )
        except asyncio.CancelledError:
            if not state.finished:
                self._abandon_turn_approvals(state)
                # A process shutdown is not a client "stop": §10.4 says the
                # turn ends ``interrupted`` so the client offers Resume.
                reason = "interrupted" if self._closing else "cancelled"
                self._mark_running_tools(
                    state, "interrupted" if self._closing else "turn_cancelled"
                )
                self._finalize(
                    state, reason, duration_ms=self._elapsed(state)
                )
        except Exception as exc:  # noqa: BLE001 - a turn never escapes to the caller
            if not state.finished:
                self._abandon_turn_approvals(state)
                # Only the exception's class name is logged. ``str(exc)`` can
                # carry a prompt, a URL with a token in it, or a provider body,
                # and the logging contract forbids free text.
                log(
                    "turn_crashed",
                    request_id=current_request_id(),
                    thread_id=state.thread_id,
                    turn=state.turn["id"],
                    error_code=_error_code(type(exc).__name__),
                    status="error",
                    step=state.steps,
                )
                self._emit_error(
                    state, "provider_error", retryable=True, details=None, step=state.steps
                )
                self._finalize(
                    state,
                    "error",
                    duration_ms=self._elapsed(state),
                    error_code="provider_error",
                )
        finally:
            with self._projection_lock:
                self._live_blocks.pop(state.assistant_id, None)
            self._waiting_approval.pop(turn_id, None)
            self._cancel.pop(turn_id, None)
            self._tasks.pop(turn_id, None)
            done = self._done.get(turn_id)
            if done is not None:
                done.set()
            self.store.touch_thread(
                state.thread_id, tenant_id=state.tenant.tenant_id
            )
            self.bus.publish(state.thread_id)

    def _history_messages(self, state: _TurnState) -> list[dict[str, Any]]:
        """The bounded prior conversation, oldest first, before the current text.

        The store returns a verified, tenant-scoped suffix of completed pairs
        for this thread, ordered by the original user message, so a retry
        replays the context of its question and never its own failed reply.
        Only each pair's exact text blocks are serialized: tool arguments,
        cards, attachments, and sources are never part of the prompt.

        Scheduled runs stay current-only. A proactive run acts on the
        ``scheduler`` surface (``ProactiveRunner._tenant_context``), reuses one
        dedicated thread per schedule, and must not accumulate unattended
        prompt history, so its turns get no prior pairs at all. A retry whose
        persisted run keeps the scheduler labels is also current-only even
        though the retry request itself is interactive.

        A pair whose text carries a configured known secret value is dropped
        together with every older pair. The scan covers the wire projection and
        the exact no-separator concatenation of the stored blocks, so a value
        split across two text blocks around a tool card cannot slip through.
        That bounded policy is the only guarantee offered: an arbitrary or
        rotated credential this process was never configured with, or a value
        obfuscated with whitespace the projection preserves, is not detectable.
        A scoped storage or decode fault degrades to no history instead of
        failing the turn.
        """

        if state.scheduled:
            return []
        try:
            pairs = self.store.history_pairs(
                state.thread_id,
                user_message_id=state.user_id,
                tenant_id=state.tenant.tenant_id,
            )
        except (sqlite3.Error, ValueError, TypeError, RecursionError):
            log(
                "history_unavailable",
                thread_id=state.thread_id,
                status="error",
                count=0,
            )
            return []
        if not pairs:
            return []
        newest_offending = -1
        for index, pair in enumerate(pairs):
            if any(
                secret in pair["user_text"]
                or secret in pair["assistant_text"]
                or secret in pair["seam_text"]
                for secret in self._secret_values
            ):
                newest_offending = index
        messages: list[dict[str, Any]] = []
        for pair in pairs[newest_offending + 1 :]:
            messages.append({"role": "user", "content": pair["user_text"]})
            messages.append({"role": "assistant", "content": pair["assistant_text"]})
        return messages

    def _qualification_request_fits(
        self, messages: Sequence[Mapping[str, Any]]
    ) -> bool:
        """Whether this exact first provider request fits the sealed projector.

        The sealed Local profile admits only a 1..=31-message, odd,
        user-started alternating text transcript with no NUL, at most 4 KiB of
        strict UTF-8 per content and 16 KiB in total, and a raw provider JSON
        body of at most 64 KiB. The content bounds cannot imply the raw bound:
        JSON escaping can expand a fitting control-heavy transcript by up to
        six times. So the size check is made on the exact payload the provider
        composes for the first loop step and encoded by HTTPX's public
        ``json=`` request encoder, not on a duplicated shape or a separate
        serializer. A constructed in-memory request is used only for its
        content bytes; no connection is opened.

        The fixed Local composer supplies the remaining projector inputs: the
        model must be exactly ``kelp-preview-local``, the loop's first step uses
        ``min(max_tokens_per_step, max_output_tokens)`` as an exact integer in
        1..=4096, temperature is the actual ``ChatRequest`` default (finite and
        in 0..=2), and tools are empty. A non-empty tool list is refused here
        because the sealed projector admits no ``tools`` member at all. A JSON
        encoding fault fails closed. Nothing is sliced, truncated, or dropped
        to make the request fit; the caller refuses the turn.

        For this fixed runtime the 64 KiB raw cap also covers the projector's
        64 KiB re-encoded cap: projection keeps the same role/content strings
        and compact separators, drops the model/stream/options members, and
        both encoders use the same escapes for valid Python strings (C0
        controls, quote and backslash; non-ASCII and DEL stay literal), so the
        gateway body cannot be longer than the raw body measured here. This is
        scoped to the fixed Local first-step payload, not a general JSON claim.
        """

        if not self._qualification_transcript_fits(messages):
            return False
        if self._model != _QUALIFICATION_MODEL or self._tools:
            return False
        try:
            max_tokens = min(
                self._budget.max_tokens_per_step,
                self._budget.max_output_tokens,
            )
        except (TypeError, ValueError):
            return False
        if (
            type(max_tokens) is not int
            or not 1 <= max_tokens <= _QUALIFICATION_MAX_TOKENS
        ):
            return False
        try:
            request = ChatRequest(
                model=self._model,
                messages=messages,
                max_tokens=max_tokens,
            )
            temperature = request.temperature
            if (
                not isinstance(temperature, (int, float))
                or isinstance(temperature, bool)
                or not math.isfinite(temperature)
                or not (
                    _QUALIFICATION_MIN_TEMPERATURE
                    <= temperature
                    <= _QUALIFICATION_MAX_TEMPERATURE
                )
            ):
                return False
            payload = completion_payload(request)
            body = httpx.Request(
                "POST", "http://127.0.0.1/", json=payload
            ).content
        except (TypeError, ValueError):
            return False
        return len(body) <= _QUALIFICATION_RAW_BYTES

    @staticmethod
    def _qualification_transcript_fits(
        messages: Sequence[Mapping[str, Any]],
    ) -> bool:
        """Whether the selected transcript shape and content bounds fit.

        The check is exercised only under the qualification option. It runs on
        the actual messages the loop would receive: the store's existing
        bounded, tenant-scoped, secret-filtered suffix plus the current prompt.
        The sealed projector requires 1..=31 messages, an odd count, exactly
        the ``role`` and ``content`` keys, strict alternation from ``user`` to
        ``assistant`` and back, no NUL in any content, and strict UTF-8 content
        of at most 4 KiB each and 16 KiB in total. A lone surrogate is not a
        valid transcript and fails closed. Oversize content is never sliced,
        truncated, or made to fit by dropping pairs; the caller refuses instead.
        """

        count = len(messages)
        if count == 0 or count > _QUALIFICATION_MAX_MESSAGES or count % 2 == 0:
            return False
        total = 0
        for index, message in enumerate(messages):
            if not isinstance(message, Mapping) or set(message) != {
                "role",
                "content",
            }:
                return False
            expected_role = "user" if index % 2 == 0 else "assistant"
            if message.get("role") != expected_role:
                return False
            content = message.get("content")
            if not isinstance(content, str) or "\x00" in content:
                return False
            try:
                size = len(content.encode("utf-8", "strict"))
            except UnicodeEncodeError:
                return False
            if size > _QUALIFICATION_MESSAGE_BYTES:
                return False
            total += size
            if total > _QUALIFICATION_REQUEST_BYTES:
                return False
        return True

    def _tenant_workspace(self, tenant_id: str) -> str | None:
        """Tool file scope for one tenant; the owner keeps the configured root.

        A non-owner tenant needs a workspace. The service's configured root is
        preferred; otherwise the database's parent directory is the same
        default layout the artifact registry already assumes.
        """

        if tenant_id == OWNER_TENANT_ID:
            return self._workspace_root
        base = self._workspace_root
        if base is None:
            store_path = getattr(self.store, "path", None)
            if store_path is None:
                return None
            base = str(Path(store_path).parent.parent)
        return str(tenant_workspace_root(base, tenant_id))

    def _make_executor(
        self,
        approval_hook: Any,
        *,
        turn_id: str | None = None,
        thread_id: str | None = None,
        tenant: TenantContext | str | None = None,
    ) -> Any:
        if self._tool_executor_factory is not None:
            return self._tool_executor_factory(approval_hook)
        if self._registry is not None:
            context = self._ctx(tenant)
            return GuardedRegistryToolExecutor(
                self._registry,
                approval=approval_hook,
                secrets=self._secrets,
                workspace_root=self._tenant_workspace(context.tenant_id),
                # KEL-20: the registry writes one ``skill_invoked`` line per
                # call, attributed to the turn that made it.
                audit=self._audit,
                turn_id=turn_id,
                # The turn, not the model's arguments, decides which documents a
                # skill may read. A turn without a thread resolves nothing. The
                # registry consults this once for ``docs.answer`` and hands the
                # handler only the resolved path.
                artifact_resolver=_TurnArtifactResolver(
                    self.artifacts,
                    thread_id=thread_id,
                    tenant=context,
                ),
                # ``schedule.create`` is screened against the configured exact
                # values here, before the registry can request approval, run
                # the handler, or build its separate unguarded store.
                contains_known_value=self.contains_known_value,
            )
        return None

    def _handle_kernel_event(self, state: _TurnState, event: Any) -> None:
        if isinstance(event, kernel_events.TurnStarted):
            state.model = event.model
            self.store.update_message(state.user_id, status="complete")
            self._emit(
                state.thread_id,
                "turn_started",
                {
                    "turn_id": state.turn["id"],
                    "message_id": state.assistant_id,
                    "model": event.model,
                    "limits": {
                        "max_steps": event.max_steps,
                        "max_output_tokens": event.max_output_tokens,
                        "max_tool_calls": event.max_tool_calls,
                        "max_wall_seconds": event.max_wall_seconds,
                    },
                },
            )
            return

        if isinstance(event, kernel_events.TokenDelta):
            self.store.require_no_current_transaction()
            with self._projection_lock:
                blocks = state.blocks.copy()
                text_open = self._append_text(blocks, state.text_open, event.text)
                steps = max(state.steps, event.step)
                # A snapshot must see the token and its projected blocks
                # together. Only the outermost writer knows COMMIT succeeded.
                with self.store.transaction(require_outermost=True):
                    self.store.append_event(
                        state.thread_id,
                        "token_delta",
                        {
                            "turn_id": state.turn["id"],
                            "message_id": state.assistant_id,
                            "text": event.text,
                            "step": event.step,
                        },
                    )
                    self.store.update_message(state.assistant_id, blocks=blocks)
                # Keep the live alias, but do not expose staged text on rollback.
                state.blocks[:] = blocks
                state.text_open = text_open
                state.steps = steps
            self.bus.publish(state.thread_id)
            return

        if isinstance(event, kernel_events.ToolCallStarted):
            state.steps = max(state.steps, event.step)
            state.text_open = False
            tool_name = self._observable_tool(event.name)
            display_name = self._owner_tool_name(event.name)
            log(
                "tool_call_started",
                thread_id=state.thread_id,
                turn=state.turn["id"],
                tool=tool_name,
                status="started",
                step=event.step,
            )
            effects = self._effects_for(event.name)
            # The loop is the projection boundary: ``event.arguments`` is
            # already the owner-side projection (or inert when the seam failed),
            # so this layer must not run the projector again. Only an exact dict
            # is read: a Mapping subclass would run code on its own accessors,
            # and projection already guarantees a plain object.
            arguments = event.arguments if type(event.arguments) is dict else {}
            redacted = cards.redact_arguments(
                arguments, secrets=self._secret_values
            )
            block = {
                "type": "tool_call",
                "call_id": event.call_id,
                "tool": display_name,
                "label": cards.tool_label(display_name),
                "summary": cards.summarize_arguments(display_name, redacted),
                "status": "running",
                "duration_ms": None,
                "effects": list(effects),
                "approval_id": None,
                "detail": {
                    "arguments": redacted,
                    "result_summary": None,
                    "result": None,
                    "error": None,
                },
            }
            state.blocks.append(block)
            # Record the reference this call asked for, not the reference its
            # output later claims. Ephemeral turn state only; the reducer pops
            # it when the call settles, so it is bounded by the tool budget.
            if event.name == "docs.answer":
                requested = _docs_reference(arguments)
                if requested is not None:
                    state.requested_artifacts[event.call_id] = requested
            self._flush(state, force=True)
            self._emit(
                state.thread_id,
                "tool_call_started",
                {
                    "turn_id": state.turn["id"],
                    "message_id": state.assistant_id,
                    "call_id": event.call_id,
                    "tool": display_name,
                    "label": block["label"],
                    "summary": block["summary"],
                    "arguments": block["detail"]["arguments"],
                    "effects": block["effects"],
                    "step": event.step,
                },
            )
            return

        if isinstance(event, kernel_events.ToolCallFinished):
            state.steps = max(state.steps, event.step)
            state.tool_calls += 1
            tool_name = self._observable_tool(event.name)
            display_name = self._owner_tool_name(event.name)
            block = self._tool_block(state, event.call_id)
            if block is None:  # pragma: no cover - started always precedes
                block = {
                    "type": "tool_call",
                    "call_id": event.call_id,
                    "tool": display_name,
                    "label": cards.tool_label(display_name),
                    "summary": "",
                    "status": "running",
                    "duration_ms": None,
                    "effects": self._effects_for(event.name),
                    "approval_id": None,
                    "detail": {"arguments": {}, "result": None, "error": None},
                }
                state.blocks.append(block)
            block["status"] = "done" if event.ok else "failed"
            # ``event.error`` and ``event.result`` are already the loop's
            # owner-side projections (bounded, closed-vocabulary, exact plain
            # dicts). Persist them directly; re-running the projector here would
            # both duplicate work and turn a projector fault that the loop
            # already contained into a failed turn. ``_scrub`` stays as tenant
            # redaction only, and only an exact dict is traversed.
            curated_error = event.error if type(event.error) is dict else None
            error_code: str | None = None
            if not event.ok:
                code = curated_error.get("code") if curated_error is not None else None
                error_code = _error_code(code)
                if code == "approval_denied":
                    block["status"] = "blocked"
                elif code in {"expired", "approval_expired"}:
                    block["status"] = "expired"
                approval_id = block.get("approval_id")
                if approval_id:
                    approval = self.store.get_approval(
                        str(approval_id), tenant_id=state.tenant.tenant_id
                    )
                    if approval is not None and approval["status"] == "expired":
                        block["status"] = "expired"
                    elif approval is not None and approval["status"] == "denied":
                        block["status"] = "blocked"
            block["duration_ms"] = event.duration_ms
            detail = block.setdefault("detail", {})
            curated_result = event.result
            result = (
                self._scrub(curated_result)
                if type(curated_result) is dict
                else curated_result
            )
            detail["result"] = result
            detail["error"] = (
                self._scrub(curated_error)
                if curated_error is not None
                else None
            )

            artifact_meta = None
            docs_refused = False
            if event.name == "docs.answer":
                expected = state.requested_artifacts.pop(event.call_id, None)
                if event.ok:
                    # A success envelope is projected only when it describes
                    # the reference this call asked for and that artifact is
                    # still attached to this thread/tenant. Otherwise the call
                    # is presented as the fixed absence, and its card, sources,
                    # and raw result are suppressed.
                    artifact_meta = self._resolve_docs_artifact(state, expected, result)
                    docs_refused = artifact_meta is None
                    if docs_refused:
                        block["status"] = "failed"
                        detail["result"] = None
                        detail["error"] = {"code": "artifact_not_found"}
            detail["result_summary"] = _result_summary(
                event.name, None if docs_refused else result, event.ok and not docs_refused
            )

            new_sources = cards.sources_from_envelope(
                event.name,
                None if docs_refused else result,
                artifact=artifact_meta,
            )
            merged, total = cards.merge_sources(state.sources, new_sources)
            sources_changed = len(merged) != len(state.sources) or total != state.sources_total
            state.sources, state.sources_total = merged, total
            if sources_changed:
                self.store.update_message(
                    state.assistant_id, sources=state.sources, sources_total=total
                )

            cards.apply_sweeps(state.blocks)
            if block.get("approval_id"):
                self._settle_approval(state, block["approval_id"])
            tool_status = str(
                block.get("status") or ("done" if event.ok else "failed")
            )
            # Error codes stay out of metric labels: they are request-scoped
            # diagnostics and would multiply the series without bound.
            self._metrics.observe_tool(tool_name, tool_status)
            if event.waited_ms > 0:
                self._metrics.observe_approval_wait(event.waited_ms / 1000.0)
            request_id = current_request_id()
            log(
                "tool_call",
                request_id=request_id,
                thread_id=state.thread_id,
                turn=state.turn["id"],
                tool=tool_name,
                status=tool_status,
                error_code=error_code,
                duration_ms=event.duration_ms,
                step=event.step,
            )
            audit_extra: dict[str, Any] = {}
            if error_code is not None:
                audit_extra["error_code"] = error_code
            self._record_audit(
                "tool_call",
                tenant_id=state.tenant.tenant_id,
                turn_id=state.turn["id"],
                request_id=request_id,
                tool=tool_name,
                outcome=tool_status,
                duration_ms=event.duration_ms,
                extra=audit_extra,
            )
            self._flush(state, force=True)
            self._emit(
                state.thread_id,
                "tool_call_finished",
                {
                    "turn_id": state.turn["id"],
                    "message_id": state.assistant_id,
                    "call_id": event.call_id,
                    "tool": display_name,
                    "ok": event.ok,
                    "status": block["status"],
                    "duration_ms": event.duration_ms,
                    "result_summary": detail.get("result_summary"),
                    "error": detail.get("error"),
                    "detail": detail,
                    "step": event.step,
                },
            )
            if sources_changed:
                self._emit_sources(state)
            if artifact_meta is not None:
                self._emit_artifact(state, artifact_meta)
            return

        if isinstance(event, kernel_events.UsageUpdated):
            state.steps = max(state.steps, event.step)
            state.input_tokens = event.total_input_tokens
            state.output_tokens = event.total_output_tokens
            state.estimated_cost_usd = event.estimated_cost_usd
            self._emit(
                state.thread_id,
                "usage_updated",
                {
                    "turn_id": state.turn["id"],
                    "message_id": state.assistant_id,
                    "model": event.model,
                    "input_tokens": event.input_tokens,
                    "output_tokens": event.output_tokens,
                    "estimated_cost_usd": event.estimated_cost_usd,
                    "step": event.step,
                },
            )
            return

        if isinstance(event, kernel_events.Error):
            state.steps = max(state.steps, event.step)
            self._emit_error(
                state,
                event.code,
                retryable=event.retryable,
                details=self._scrub(event.details),
                step=event.step,
            )
            return

        if isinstance(event, kernel_events.TurnFinished):
            state.steps = max(state.steps, event.steps)
            state.tool_calls = max(state.tool_calls, event.tool_calls)
            state.input_tokens = event.input_tokens
            state.output_tokens = event.output_tokens
            state.estimated_cost_usd = event.estimated_cost_usd
            state.usage_persisted = event.usage_persisted
            self._finalize(
                state,
                event.reason,
                duration_ms=event.duration_ms,
            )
            return

    # -- blocks ------------------------------------------------------------

    def _append_text(
        self, blocks: list[dict[str, Any]], text_open: bool, text: str
    ) -> bool:
        if text == "":
            return text_open
        if text_open and blocks and blocks[-1].get("type") == "text":
            tail = blocks[-1]
            blocks[-1] = {**tail, "text": str(tail.get("text") or "") + text}
        else:
            blocks.append({"type": "text", "text": text})
        return True

    def _tool_block(self, state: _TurnState, call_id: str) -> dict[str, Any] | None:
        for block in state.blocks:
            if block.get("type") == "tool_call" and block.get("call_id") == call_id:
                return block
        return None

    def _flush(self, state: _TurnState, *, force: bool = False) -> None:
        # The read model is written with the event that changed it. ``force`` is
        # kept for callers that flush at a block boundary for clarity.
        self.store.update_message(state.assistant_id, blocks=state.blocks)

    def _mark_running_tools(self, state: _TurnState, code: str) -> None:
        for block in state.blocks:
            if block.get("type") == "tool_call" and block.get("status") in {
                "running",
                "waiting_approval",
            }:
                block["status"] = "failed"
                detail = block.setdefault("detail", {})
                if isinstance(detail, dict):
                    detail["error"] = {"code": code}

    # -- cards -------------------------------------------------------------

    def _resolve_docs_artifact(
        self,
        state: _TurnState,
        expected: tuple[str, str] | None,
        result: Any,
    ) -> dict[str, Any] | None:
        """The registry row for a settled ``docs.answer`` call, or ``None``.

        The settled envelope must name exactly the ``(handle, kind)`` the call
        requested (``expected``), and that artifact must still be attached to
        this turn's thread in this turn's tenant. Any disagreement, a missing
        originating reference, or an artifact that is no longer attached is the
        same fixed ``artifact_not_found``. On refusal the caller suppresses the
        card, the document sources, and the raw result, so a forged or stale
        reference cannot project another file's answer into this thread.
        """

        output = result.get("output") if type(result) is dict else None
        settled = _artifact_key(
            output.get("artifact") if type(output) is dict else None
        )
        if expected is None or settled != expected:
            self._emit_error(
                state,
                "artifact_not_found",
                retryable=False,
                details=None,
                step=state.steps,
            )
            return None
        handle, kind = expected
        try:
            meta, _path = self.artifacts.resolve_attached(
                handle,
                thread_id=state.thread_id,
                kind=kind,
                tenant=state.tenant,
            )
        except ArtifactError:
            self._emit_error(
                state,
                "artifact_not_found",
                retryable=False,
                details=None,
                step=state.steps,
            )
            return None
        return meta

    def _emit_sources(self, state: _TurnState) -> None:
        self._flush(state, force=True)
        self._emit(
            state.thread_id,
            "sources_ready",
            {
                "turn_id": state.turn["id"],
                "message_id": state.assistant_id,
                "sources": state.sources,
                "sources_total": state.sources_total,
            },
        )

    def _emit_artifact(self, state: _TurnState, meta: Mapping[str, Any]) -> None:
        try:
            card = self.artifacts.card(
                str(meta["handle"]), thread_id=state.thread_id, tenant=state.tenant
            )
        except ArtifactError:  # pragma: no cover - meta was just resolved
            return
        state.blocks.append({"type": "artifact", "artifact": card})
        state.text_open = False
        self._flush(state, force=True)
        self._emit(
            state.thread_id,
            "artifact_ready",
            {
                "turn_id": state.turn["id"],
                "message_id": state.assistant_id,
                "artifact": card,
            },
        )

    def _emit_error(
        self,
        state: _TurnState,
        code: str,
        *,
        retryable: bool,
        details: Mapping[str, Any] | None,
        step: int,
    ) -> None:
        # The code is a stable, internal token; it is safe (and useful) to keep
        # in logs and audit. It never becomes a metric label, and the message
        # text is generated copy, not provider output.
        error_code = _error_code(code)
        if error_code is not None:
            # Last error wins, so a fatal failure after a recovered one is the
            # code the finished turn reports.
            state.error_code = error_code
        request_id = current_request_id()
        log(
            "turn_error",
            request_id=request_id,
            thread_id=state.thread_id,
            turn=state.turn["id"],
            error_code=error_code,
            status="error",
            step=step,
        )
        audit_extra: dict[str, Any] = {}
        if error_code is not None:
            audit_extra["error_code"] = error_code
        self._record_audit(
            "turn_error",
            tenant_id=state.tenant.tenant_id,
            turn_id=state.turn["id"],
            request_id=request_id,
            outcome="error",
            extra=audit_extra,
        )
        self._emit(
            state.thread_id,
            "error",
            {
                "turn_id": state.turn["id"],
                "message_id": state.assistant_id,
                "code": code,
                "message": cards.error_copy(code),
                "retryable": retryable,
                "user_fixable": False,
                "details": dict(details) if details else None,
                "step": step,
            },
        )

    def _finalize(
        self,
        state: _TurnState,
        reason: str,
        *,
        duration_ms: int,
        error_code: str | None = None,
    ) -> None:
        if state.finished:
            return
        state.finished = True
        # The turn is over: drop the ephemeral per-call reference map so an
        # interrupted call cannot leave a binding behind.
        state.requested_artifacts.clear()
        # An explicit code wins. Otherwise only an ``error`` end inherits the
        # turn's last code: a recovered mid-turn error must not label a turn
        # that went on to finish normally.
        code = _error_code(error_code)
        if code is None and reason == "error":
            code = state.error_code
        status = MESSAGE_STATUS_BY_REASON.get(reason, "error")
        self.store.update_message(state.user_id, status="complete")
        self._mark_running_tools(
            state, "turn_cancelled" if reason == "cancelled" else "tool_error"
        )
        self.store.update_message(
            state.assistant_id, status=status, blocks=state.blocks
        )
        usage = {
            "model": state.model,
            "input_tokens": state.input_tokens,
            "output_tokens": state.output_tokens,
            "estimated_cost_usd": state.estimated_cost_usd,
            "usage_persisted": state.usage_persisted,
        }
        self.store.update_turn(
            state.turn["id"],
            state="finished",
            reason=reason,
            finished_at=iso_now(self._now()),
            usage=usage,
        )
        # P3-1: settle the run with the same terminal outcome as the turn. A
        # late or duplicate writer loses at the store's terminal guard.
        self._close_run(state, reason, code)
        request_id = current_request_id()
        self._metrics.observe_turn(reason, max(0.0, duration_ms / 1000.0))
        self._metrics.add_tokens("input", state.model, state.input_tokens)
        self._metrics.add_tokens("output", state.model, state.output_tokens)
        if state.estimated_cost_usd is not None:
            self._metrics.add_cost(state.estimated_cost_usd)
        # The turn's usage record is already on disk (the kernel persists it
        # before ``TurnFinished``), so republish the day/month totals here: a
        # scrape after the turn must show the spend it just added, not the
        # total from before it (KEL-18 review M1).
        self.publish_spend_metrics()
        log(
            "turn_finished",
            request_id=request_id,
            thread_id=state.thread_id,
            turn=state.turn["id"],
            status=reason,
            error_code=code,
            duration_ms=duration_ms,
            model=state.model,
        )
        audit_extra: dict[str, Any] = {"thread_id": state.thread_id}
        if code is not None:
            audit_extra["error_code"] = code
        self._record_audit(
            "turn_finished",
            tenant_id=state.tenant.tenant_id,
            turn_id=state.turn["id"],
            request_id=request_id,
            outcome=reason,
            duration_ms=duration_ms,
            extra=audit_extra,
        )
        self._emit(
            state.thread_id,
            "turn_finished",
            {
                "turn_id": state.turn["id"],
                "message_id": state.assistant_id,
                "message_status": status,
                "reason": reason,
                "steps": state.steps,
                "tool_calls": state.tool_calls,
                "input_tokens": state.input_tokens,
                "output_tokens": state.output_tokens,
                "estimated_cost_usd": state.estimated_cost_usd,
                "duration_ms": duration_ms,
                "usage_persisted": state.usage_persisted,
            },
        )

    # -- approvals ---------------------------------------------------------

    def _approval_hook(self, state: _TurnState) -> Callable[[SkillApprovalRequest], Awaitable[bool]]:
        async def hook(request: SkillApprovalRequest) -> bool:
            return await self._request_skill_approval(state, request)

        return hook

    async def _request_skill_approval(
        self, state: _TurnState, request: SkillApprovalRequest
    ) -> bool:
        self.store.require_no_current_transaction()
        approval_id = new_id("apr")
        now = self._now()
        requested_at = iso_now(now)
        expires_at = iso_now(now + timedelta(seconds=self._approval_ttl))
        call_id = self._current_call_id(state)
        card = cards.approval_card(
            approval_id=approval_id,
            source="skill",
            thread_id=state.thread_id,
            turn_id=state.turn["id"],
            call_id=call_id,
            tool=request.tool,
            skill=request.skill,
            effects=request.effects,
            arguments=request.arguments,
            scopes=request.scopes,
            arguments_digest=request.argument_hash,
            requested_at=requested_at,
            expires_at=expires_at,
            title=_approval_title(request.tool),
            secrets=self._secret_values,
        )
        self.store.save_approval(card, tenant_id=state.tenant.tenant_id)
        self._attach_approval(state, card)
        request_id = current_request_id()
        log(
            "approval_requested",
            request_id=request_id,
            thread_id=state.thread_id,
            turn=state.turn["id"],
            tool=request.tool,
            approval_id=approval_id,
            status="pending",
        )
        self._record_audit(
            "approval_requested",
            tenant_id=state.tenant.tenant_id,
            turn_id=state.turn["id"],
            request_id=request_id,
            tool=request.tool,
            decision="pending",
            argument_hash=request.argument_hash,
        )
        if state.scheduled or state.approvals_denied:
            # Scheduled work has no approval authority. A run-backed turn whose
            # authoritative run row is missing also fails closed here, while
            # its prompt still runs. Settle the card as a denied resolution
            # synchronously, before a waiter is installed or the handler can be
            # released. The approval row does exist transiently, but dispatch is
            # never granted: if another writer races a decision onto it, the
            # denial loses and the card is closed without execution. The denial
            # keeps the existing reason behavior: the proactive runner still
            # observes a denied card and parks the run.
            actor = _SCHEDULE_ACTOR if state.scheduled else "system"
            _resolved, applied = self._record_resolution(
                state,
                approval_id,
                "denied",
                executed=False,
                actor=actor,
            )
            if not applied:
                # Another writer won (for example an approval landed first).
                # The handler is still not released; close that card without
                # executing anything rather than leaving it consumable.
                self._abandon_approval(state, approval_id, actor=actor)
            return False
        waiter = asyncio.Event()
        loop = asyncio.get_running_loop()
        self._waiters[approval_id] = waiter
        self._waiter_loops[approval_id] = loop
        self._waiting_approval[state.turn["id"]] = approval_id
        timeout = max(
            0.0,
            (
                datetime.fromisoformat(expires_at.replace("Z", "+00:00")) - now
            ).total_seconds(),
        )
        cancelled = False
        try:
            cancelled = await self._wait_for_decision(state, waiter, timeout)
        except asyncio.CancelledError:
            # A hard cancel can still land here; never leave the decision
            # dangling (see ``_abandon_approval``).
            self._abandon_approval(state, approval_id)
            raise
        finally:
            self._waiters.pop(approval_id, None)
            self._waiter_loops.pop(approval_id, None)
            self._waiting_approval.pop(state.turn["id"], None)
        if cancelled:
            self._abandon_approval(state, approval_id)
            return False
        with self._approval_lock:
            current = self.store.get_approval(
                approval_id, tenant_id=state.tenant.tenant_id
            )
            token = self._cancel.get(state.turn["id"])
            if token is not None and token.cancelled:
                self._abandon_approval(state, approval_id)
                return False
            if current is not None and current["status"] == "approved":
                if (
                    current.get("arguments_digest") != request.argument_hash
                    or current.get("tool") != request.tool
                    or current.get("turn_id") != state.turn["id"]
                ):
                    # Preserve invalidation of a card already known to be for
                    # a different request. A later consume guard miss is not
                    # evidence that a still-approved card should be expired.
                    self._record_resolution(
                        state, approval_id, "expired", executed=False,
                        allowed_from=("approved",),
                    )
                    return False
                # The guarded write checks identity and expiry after all locks
                # are acquired. Hold the approval lock across it to order Stop.
                resolved, applied = self._record_resolution(
                    state,
                    approval_id,
                    "consumed",
                    executed=True,
                    allowed_from=("approved",),
                    skill_execution=SkillApprovalExecution(
                        turn_id=state.turn["id"],
                        tool=request.tool,
                        arguments_digest=request.argument_hash,
                        now=self._now,
                    ),
                )
                return applied and resolved["status"] == "consumed"
            if current is not None and current["status"] == "pending":
                self._record_resolution(state, approval_id, "expired", executed=False)
            return False

    async def _wait_for_decision(
        self,
        state: _TurnState,
        waiter: asyncio.Event,
        timeout: float,
    ) -> bool:
        """Wait for a decision or Stop, whichever comes first.

        Polling in small slices keeps Stop cooperative: the turn ends promptly
        without a hard cancel that could strand the approval (§5.3, §14.1).
        Returns ``True`` when Stop won and the approval must be abandoned.
        """

        token = self._cancel.get(state.turn["id"])
        deadline = time.monotonic() + timeout
        while True:
            if token is not None and token.cancelled:
                return True
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return False
            try:
                await asyncio.wait_for(
                    waiter.wait(), timeout=min(_APPROVAL_POLL_SECONDS, remaining)
                )
                break
            except asyncio.TimeoutError:
                continue
        return token is not None and token.cancelled

    def _abandon_turn_approvals(self, state: _TurnState) -> None:
        """Close approvals a stopped turn can no longer honour."""

        for card in self.store.list_approvals(
            thread_id=state.thread_id,
            limit=200,
            tenant_id=state.tenant.tenant_id,
        ):
            if card.get("turn_id") != state.turn["id"]:
                continue
            self._abandon_approval(state, str(card["id"]))

    def _abandon_approval(
        self,
        state: _TurnState,
        approval_id: str,
        *,
        actor: str = "owner",
    ) -> None:
        """Settle one approval whose turn is over.

        A card left ``pending`` stays decidable, and a later Approve would have
        no waiter to consume it; an ``approved`` card left behind promises a run
        that never happens. Both are closed here, without executing anything.
        """

        card = self.store.get_approval(
            approval_id, tenant_id=state.tenant.tenant_id
        )
        if card is None or card.get("source") == "openshell":
            return
        if card.get("status") == "pending":
            self._record_resolution(
                state, approval_id, "expired", executed=False, actor=actor
            )
        elif card.get("status") == "approved":
            self._record_resolution(
                state,
                approval_id,
                "consumed",
                executed=False,
                allowed_from=("approved",),
                actor=actor,
            )

    def _current_call_id(self, state: _TurnState) -> str | None:
        for block in reversed(state.blocks):
            if block.get("type") == "tool_call":
                return str(block.get("call_id"))
        return None

    def _attach_approval(self, state: _TurnState, card: dict[str, Any]) -> None:
        call_id = card.get("call_id")
        for block in state.blocks:
            if block.get("type") == "tool_call" and block.get("call_id") == call_id:
                block["approval_id"] = card["id"]
                block["status"] = "waiting_approval"
        state.blocks.append({"type": "approval", "approval": card})
        state.text_open = False
        self._flush(state, force=True)
        self._emit(
            state.thread_id,
            "approval_requested",
            {
                "turn_id": state.turn["id"],
                "message_id": state.assistant_id,
                "approval": card,
            },
        )

    def get_approval(
        self, approval_id: str, *, tenant: TenantContext | str | None = None
    ) -> dict[str, Any]:
        context = self._ctx(tenant)
        card = self.store.get_approval(
            approval_id, tenant_id=context.tenant_id
        )
        if card is None:
            raise ChatError("unknown_approval", status=404)
        if self.store.get_thread(
            str(card.get("thread_id") or ""), tenant_id=context.tenant_id
        ) is None:
            raise ChatError("unknown_approval", status=404)
        return card

    def list_approvals(
        self,
        *,
        status: str | None = None,
        thread_id: str | None = None,
        limit: int = 50,
        tenant: TenantContext | str | None = None,
    ) -> list[dict[str, Any]]:
        context = self._ctx(tenant)
        cards = self.store.list_approvals(
            status=status,
            thread_id=thread_id,
            limit=limit,
            tenant_id=context.tenant_id,
        )
        return [
            card
            for card in cards
            if self.store.get_thread(
                str(card.get("thread_id") or ""), tenant_id=context.tenant_id
            )
            is not None
        ]

    def decide(
        self,
        approval_id: str,
        decision: str,
        note: str | None = None,
        *,
        actor: str = "owner",
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        context = self._ctx(tenant)
        # ``actor`` is internal attribution, never a client field: the HTTP
        # layer calls this with the default. The proactive runner passes
        # ``"schedule"`` so a headless denial is not recorded as the owner's.
        if decision not in {"approve", "deny"}:
            raise ChatError(
                "invalid_request",
                status=400,
                message="Decision must be 'approve' or 'deny'.",
                user_fixable=True,
                field="/decision",
            )
        if note is not None and len(note) > _MAX_DECISION_NOTE:
            raise ChatError(
                "invalid_request",
                status=400,
                message=f"A note is at most {_MAX_DECISION_NOTE} characters.",
                user_fixable=True,
                field="/note",
            )
        card = self.store.get_approval(
            approval_id, tenant_id=context.tenant_id
        )
        if card is None:
            raise ChatError("unknown_approval", status=404)
        if self.store.get_thread(
            str(card.get("thread_id") or ""), tenant_id=context.tenant_id
        ) is None:
            raise ChatError("unknown_approval", status=404)
        status = "approved" if decision == "approve" else "denied"
        if card.get("source") == "openshell":
            self.store.require_no_current_transaction()
            return self._decide_exec(
                card, decision, status, actor=actor, tenant=context
            )
        replay = self._replay_decision(card, status)
        if replay is not None:
            return replay
        return self._decide_card(card, status, actor=actor, tenant=context)

    def _replay_decision(
        self, card: Mapping[str, Any], status: str
    ) -> dict[str, Any] | None:
        """Answer for a card that is not pending; ``None`` means it still is."""

        current = str(card.get("status"))
        if current == "consumed":
            raise ChatError("already_used", status=409)
        if current == "expired":
            raise ChatError("expired", status=409)
        if current == status:
            return {
                "ok": True,
                "approval": dict(card),
                "executed": False,
                "idempotent": True,
            }
        if current != "pending":
            raise ChatError("not_approved", status=409)
        return None

    def _decide_card(
        self,
        card: Mapping[str, Any],
        status: str,
        *,
        actor: str = "owner",
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        """Decide a skill-runtime approval: the guarded UPDATE is the authority."""

        context = self._ctx(tenant)
        approval_id = str(card["id"])
        now = self._now()
        expires = _as_aware(
            datetime.fromisoformat(str(card["expires_at"]).replace("Z", "+00:00"))
        )
        if now >= expires:
            self._record_resolution(
                None,
                approval_id,
                "expired",
                executed=False,
                actor=actor,
                tenant=context,
            )
            raise ChatError("expired", status=409)
        updated, applied = self._record_resolution(
            None,
            approval_id,
            status,
            executed=False,
            decided_at=iso_now(now),
            allowed_from=("pending",),
            actor=actor,
            tenant=context,
        )
        if not applied:
            replay = self._replay_decision(updated, status)
            if replay is not None:
                return replay
            raise ChatError("not_approved", status=409)  # pragma: no cover
        return {
            "ok": True,
            "approval": updated,
            "executed": False,
            "idempotent": False,
        }

    def _decide_exec(
        self,
        card: Mapping[str, Any],
        decision: str,
        status: str,
        *,
        actor: str = "owner",
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        """Decide an exec approval through KEL-7, whose store owns single use."""

        context = self._ctx(tenant)
        approval_id = str(card["id"])
        try:
            if decision == "approve":
                self.approvals.approve(approval_id)
            else:
                self.approvals.deny(approval_id)
        except ApprovalExpired:
            self._record_resolution(
                None,
                approval_id,
                "expired",
                executed=False,
                actor=actor,
                tenant=context,
            )
            raise ChatError("expired", status=409) from None
        except ApprovalAlreadyUsed:
            raise ChatError("already_used", status=409) from None
        except (ApprovalNotGranted, ApprovalDenied):
            raise ChatError("not_approved", status=409) from None
        except ApprovalNotFound:
            raise ChatError("unknown_approval", status=404) from None

        updated, applied = self._record_resolution(
            None,
            approval_id,
            status,
            executed=False,
            decided_at=iso_now(self._now()),
            allowed_from=("pending",),
            actor=actor,
            tenant=context,
        )
        if not applied:
            # A concurrent decision mirrored first: report as a replay so both
            # callers agree on the same final state.
            replay = self._replay_decision(updated, status)
            if replay is not None:
                return replay
            raise ChatError("not_approved", status=409)  # pragma: no cover
        return {
            "ok": True,
            "approval": updated,
            "executed": False,
            "idempotent": False,
        }

    def _record_resolution(
        self,
        state: _TurnState | None,
        approval_id: str,
        status: str,
        *,
        executed: bool,
        decided_at: str | None = None,
        allowed_from: Sequence[str] | None = None,
        actor: str = "owner",
        tenant: TenantContext | str | None = None,
        skill_execution: SkillApprovalExecution | None = None,
    ) -> tuple[dict[str, Any], bool]:
        """Record a status change atomically; announce it only when we won.

        If the guarded write made no change, do not announce a stale decision
        or claim the skill ran. An execution consume may instead settle expiry.
        """

        self.store.require_no_current_transaction()
        context = (
            state.tenant if state is not None and tenant is None else self._ctx(tenant)
        )
        card = self.store.get_approval(
            approval_id, tenant_id=context.tenant_id
        )
        if card is None:
            if skill_execution is not None:
                return {}, False
            raise ChatError("unknown_approval", status=404)
        decided = (decided_at or iso_now(self._now())) if skill_execution is None else None
        source = (
            allowed_from
            if allowed_from is not None
            else APPROVAL_TRANSITIONS.get(status, ("pending",))
        )
        with self._projection_lock:
            # A decision row and its transcript block are one state change, so
            # the non-skill path commits them together: a snapshot reader must
            # never pair a resolved approval with a still-pending block. A
            # skill execution already demands its own outermost transaction.
            transaction = (
                self.store.transaction()
                if skill_execution is None
                else contextlib.nullcontext()
            )
            with transaction:
                updated = self.store.transition_approval(
                    approval_id,
                    status,
                    allowed_from=source,
                    decided_at=decided if status in {"approved", "denied", "expired"} else None,
                    consumed_at=decided if status == "consumed" else None,
                    tenant_id=context.tenant_id,
                    skill_execution=skill_execution,
                )
                if updated is None:
                    current = (
                        self.store.get_approval(
                            approval_id, tenant_id=context.tenant_id
                        )
                        or card
                    )
                    return current, False

                if skill_execution is not None:
                    status = updated["status"]
                    decided = updated["decided_at"]
                    executed = status == "consumed"
                    card = updated
                tool_status = {
                    "approved": "running",
                    "denied": "blocked",
                    "expired": "expired",
                }.get(status)
                message_id = _message_for_card(self.store, card)
                if message_id:
                    blocks = self._live_blocks.get(message_id)
                    if blocks is not None:
                        self._apply_resolution_to_blocks(blocks, approval_id, updated, tool_status)
                        self.store.update_message(message_id, blocks=blocks)
                    else:
                        blocks = self.store.get_blocks(message_id)
                        if self._apply_resolution_to_blocks(blocks, approval_id, updated, tool_status):
                            self.store.update_message(message_id, blocks=blocks)

        self._emit(
            updated["thread_id"],
            "approval_resolved",
            {
                "approval_id": approval_id,
                "thread_id": updated["thread_id"],
                "turn_id": updated.get("turn_id"),
                "status": status,
                "decided_at": (
                    updated.get("decided_at") if status == "consumed" else decided
                ),
                "actor": actor,
                "executed": executed,
            },
        )
        waiter = self._waiters.get(approval_id)
        loop = self._waiter_loops.get(approval_id)
        if waiter is not None:
            if loop is not None and loop.is_running():
                loop.call_soon_threadsafe(waiter.set)
            else:  # pragma: no cover - defensive
                waiter.set()
        request_id = current_request_id()
        log(
            "approval_resolved",
            request_id=request_id,
            thread_id=updated.get("thread_id"),
            turn=updated.get("turn_id"),
            tool=updated.get("tool"),
            approval_id=approval_id,
            status=status,
        )
        self._record_audit(
            "approval_resolved",
            tenant_id=context.tenant_id,
            turn_id=(
                str(updated["turn_id"])
                if updated.get("turn_id") is not None
                else None
            ),
            request_id=request_id,
            tool=(
                str(updated["tool"])
                if updated.get("tool") is not None
                else None
            ),
            decision=status,
            outcome=status,
            actor=actor,
        )
        return updated, True

    def _apply_resolution_to_blocks(
        self,
        blocks: Sequence[dict[str, Any]],
        approval_id: str,
        card: Mapping[str, Any],
        tool_status: str | None,
    ) -> bool:
        changed = False
        for block in blocks:
            if block.get("type") == "approval":
                approval = block.get("approval")
                if isinstance(approval, dict) and approval.get("id") == approval_id:
                    approval["status"] = card.get("status")
                    approval["decided_at"] = card.get("decided_at")
                    approval["consumed_at"] = card.get("consumed_at")
                    changed = True
            if (
                tool_status
                and block.get("type") == "tool_call"
                and block.get("approval_id") == approval_id
            ):
                block["status"] = tool_status
                changed = True
        return changed

    def _settle_approval(
        self, state: _TurnState, approval_id: str,
    ) -> None:
        card = self.store.get_approval(
            approval_id, tenant_id=state.tenant.tenant_id
        )
        if card is None or card.get("source") == "openshell":
            return
        if card.get("status") != "approved":
            return
        # Tool completion does not prove dispatch. Only the guarded consume
        # can report execution; any still-approved card is cleanup only.
        self._record_resolution(
            state,
            approval_id,
            "consumed",
            executed=False,
            allowed_from=("approved",),
        )

    def open_exec_approval(
        self,
        *,
        thread_id: str,
        turn_id: str | None,
        call_id: str | None,
        tool: str,
        command: Sequence[str],
        effects: Sequence[str] = ("execute",),
        blast_radius: Sequence[str] = (),
        metadata: Mapping[str, Any] | None = None,
        tenant: TenantContext | str | None = None,
    ) -> dict[str, Any]:
        """Create a card for a KEL-7 gate request, preserving its id/expiry."""

        context = self._ctx(tenant)
        if self.store.get_thread(
            thread_id, tenant_id=context.tenant_id
        ) is None:
            raise ChatError("unknown_thread", status=404)
        request = self.approvals.create(
            tool=tool,
            command=command,
            effects=effects,
            blast_radius=blast_radius,
            metadata=dict(metadata or {}),
        )
        card = cards.approval_card(
            approval_id=request.id,
            source="openshell",
            thread_id=thread_id,
            turn_id=turn_id,
            call_id=call_id,
            tool=tool,
            effects=request.effects,
            command=request.command,
            blast_radius=request.blast_radius,
            arguments={"command": list(request.command)},
            arguments_digest=request.argument_hash,
            requested_at=request.requested_at,
            expires_at=request.expires_at,
            title="Run a command",
            secrets=self._secret_values,
        )
        self.store.save_approval(card, tenant_id=context.tenant_id)
        self._emit(
            thread_id,
            "approval_requested",
            {"turn_id": turn_id, "message_id": None, "approval": card},
        )
        return card

    # -- recovery ----------------------------------------------------------

    def recover_interrupted(
        self, *, tenant: TenantContext | str | None = None
    ) -> list[str]:
        """Close turns left running by a previous process (§10.4).

        Recovery is a boot/shutdown pass, not a request. With no explicit
        tenant it settles every tenant's orphaned turns, deriving ownership
        from each turn's parent thread (the P2-3 debt: the store no longer
        assumes the constructor's tenant). A caller that names a tenant — the
        thread-delete path — only closes that tenant's turns.
        """

        explicit = None if tenant is None else self._ctx(tenant)
        closed: list[str] = []
        for turn in self.store.running_turns():
            if turn["id"] in self._tasks:
                continue
            turn_tenant = str(turn.get("tenant_id") or OWNER_TENANT_ID)
            if explicit is not None and turn_tenant != explicit.tenant_id:
                continue
            if self.store.get_thread(
                turn["thread_id"], tenant_id=turn_tenant
            ) is None:
                continue
            message_id = turn["assistant_message_id"]
            self.store.update_message(message_id, status="interrupted")
            usage = {"usage_persisted": False}
            self.store.update_turn(
                turn["id"],
                state="finished",
                reason="interrupted",
                finished_at=iso_now(self._now()),
                usage=usage,
            )
            # P3-1: a crash never leaves a run ``running``. It closes as
            # ``interrupted`` — never as a success — and a second boot finds
            # it terminal and does nothing.
            self._transition_run_for_turn(
                turn["id"],
                turn_tenant,
                RunStatus.INTERRUPTED,
                finished_at=iso_now(self._now()),
            )
            self._emit(
                turn["thread_id"],
                "turn_finished",
                {
                    "turn_id": turn["id"],
                    "message_id": message_id,
                    "message_status": "interrupted",
                    "reason": "interrupted",
                    "steps": 0,
                    "tool_calls": 0,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "estimated_cost_usd": None,
                    "duration_ms": 0,
                    "usage_persisted": False,
                },
            )
            closed.append(turn["id"])
        return closed

    # -- helpers -----------------------------------------------------------

    def _transition_run(
        self, state: _TurnState, status: RunStatus, **fields: Any
    ) -> None:
        """Advance a run without ever letting run bookkeeping fail a turn."""

        if not state.run_id:
            return
        try:
            self._runs.transition(
                state.run_id,
                status,
                tenant_id=state.tenant.tenant_id,
                **fields,
            )
        except RunError:
            # A terminal row (another writer won) or a vanished run is not a
            # reason to fail the turn; the turn write is the authority.
            return

    def _transition_run_for_turn(
        self,
        turn_id: str,
        tenant_id: str,
        status: RunStatus,
        **fields: Any,
    ) -> None:
        run = self.store.get_run_by_turn(turn_id, tenant_id=tenant_id)
        if run is None:
            return
        try:
            self._runs.transition(
                str(run["run_id"]), status, tenant_id=tenant_id, **fields
            )
        except RunError:
            return

    def _close_run(self, state: _TurnState, reason: str, error_code: str | None) -> None:
        status = _RUN_STATUS_BY_REASON.get(reason, RunStatus.FAILED)
        self._transition_run(
            state,
            status,
            finished_at=iso_now(self._now()),
            model=state.model,
            provider=self._config.provider,
            input_tokens=state.input_tokens,
            output_tokens=state.output_tokens,
            total_tokens=state.input_tokens + state.output_tokens,
            cost_usd=(
                state.estimated_cost_usd
                if state.estimated_cost_usd is not None
                else 0.0
            ),
            steps=state.steps,
            tool_calls=state.tool_calls,
            approvals=self._approval_count(state),
            error_code=error_code,
        )

    def _approval_count(self, state: _TurnState) -> int:
        """Approval decisions attached to this turn, from the store's rows.

        Counted at settle time so a decision made through the API (a different
        call path) is included. Only ids, status, and ``turn_id`` are read.
        """

        try:
            cards = self.store.list_approvals(
                thread_id=state.thread_id,
                limit=200,
                tenant_id=state.tenant.tenant_id,
            )
        except Exception:  # noqa: BLE001 - a count must not fail the close
            return 0
        decided = {"approved", "denied", "expired", "consumed"}
        return sum(
            1
            for card in cards
            if str(card.get("turn_id") or "") == state.turn["id"]
            and str(card.get("status")) in decided
        )

    def _budget_dict(self) -> dict[str, Any]:
        return {
            "max_steps": self._budget.max_steps,
            "max_output_tokens": self._budget.max_output_tokens,
            "max_tool_calls": self._budget.max_tool_calls,
            "max_wall_seconds": self._budget.max_wall_seconds,
        }

    def _effects_for(self, tool: str) -> tuple[str, ...]:
        if tool == "shell.exec":
            return ("execute",)
        if self._registry is not None and tool in self._registry:
            try:
                return self._registry.get(tool).effects
            except KeyError:  # pragma: no cover - guarded by membership
                return ()
        return ()

    def _emit(self, thread_id: str, event_type: str, payload: Mapping[str, Any]) -> None:
        self.store.append_event(thread_id, event_type, payload)
        self.bus.publish(thread_id)

    def _elapsed(self, state: _TurnState) -> int:
        if not state.started_mono:
            return 0
        return max(0, int((time.monotonic() - state.started_mono) * 1000))

    def _scrub(self, value: Any) -> Any:
        if type(value) is str:
            for secret in self._secret_values:
                value = value.replace(secret, "[redacted]")
            return value
        if type(value) is dict:
            return {key: self._scrub(item) for key, item in value.items()}
        if type(value) in (list, tuple):
            return [self._scrub(item) for item in value]
        return value

    def _consume_task_error(self, task: asyncio.Task[Any]) -> None:
        if task.cancelled():
            return
        try:
            task.exception()
        except Exception:  # pragma: no cover - never leak out of a callback
            pass


def _result_summary(tool: str, result: Mapping[str, Any] | None, ok: bool) -> str:
    if not ok:
        return "failed"
    output = result.get("output") if type(result) is dict else None
    if type(output) is not dict:
        return "done"
    if tool == "web.search":
        results = output.get("results")
        return f"{len(results)} results" if type(results) is list else "done"
    if tool == "github.read":
        kind = output.get("kind")
        if type(output.get("repo")) is dict:
            count = output["repo"].get("open_issues_count")
            return f"{count} open issues" if type(count) is int else "repository"
        return f"{kind} found" if kind else "done"
    if tool == "docs.answer":
        return "answer ready"
    return "done"


def _attachment_block(meta: Mapping[str, Any], thread_id: str) -> dict[str, Any]:
    handle = str(meta["handle"])
    # The upload is bound to this thread in the same transaction, so its URL
    # must carry the scope or the message's own link would 404 (§8).
    return {
        "type": "attachment",
        "attachment": {
            "handle": handle,
            "name": meta.get("name"),
            "kind": meta.get("kind"),
            "mime": meta.get("mime"),
            "size_bytes": meta.get("size_bytes"),
            "status": "attached",
            "open_url": f"/api/artifacts/{handle}/content?thread_id={thread_id}",
        },
    }


def _message_text(message: Mapping[str, Any]) -> str:
    for block in reversed(message.get("blocks") or []):
        if block.get("type") == "text":
            return str(block.get("text") or "")
    return ""


def _as_aware(value: datetime) -> datetime:
    return value if value.tzinfo is not None else value.replace(tzinfo=timezone.utc)


def _approval_title(tool: str) -> str:
    return {
        "schedule.create": "Create a recurring task",
        "github.write": "Open a GitHub pull request",
        "shell.exec": "Run a command",
    }.get(tool, f"Use {cards.tool_label(tool)}")


def _message_for_card(store: ChatStore, card: Mapping[str, Any]) -> str | None:
    turn_id = card.get("turn_id")
    if not turn_id:
        return None
    turn = store.get_turn(str(turn_id))
    return str(turn["assistant_message_id"]) if turn is not None else None
