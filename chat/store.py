"""Durable chat store (KEL-8).

SQLite read model plus the append-only wire log described in
``docs/CHAT_SPEC.md`` §13. One writer, ``0600``, WAL. Every state change and the
event that announces it are written under one transaction, so a snapshot can
never disagree with the stream.

The store knows nothing about HTTP, providers, or cards: payloads are opaque
JSON objects produced by ``chat.cards`` and ``chat.service``.
"""

from __future__ import annotations

import base64
import json
import os
import re
import sqlite3
import threading
import uuid
from contextlib import contextmanager, suppress
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Callable, Iterator, Mapping, Sequence

from openshell.audit import AuditLog

from .tenancy import OWNER_TENANT_ID, TenantMismatchError, validate_tenant_id

__all__ = [
    "APPROVAL_TRANSITIONS",
    "ChatStore",
    "LIVE_TURN_STATES",
    "RUN_STATUSES",
    "RUN_TERMINAL_STATUSES",
    "SHARE_ID_LENGTH",
    "SkillApprovalExecution",
    "ThreadBusyError",
    "ThreadGoneError",
    "iso_now",
    "new_id",
    "scrub_artifact_handles",
]

_SCHEMA = """
-- P2-1: the tenant registry. Only ``owner`` is admitted today, but making the
-- id an explicit row keeps the boundary in data rather than in a comment.
CREATE TABLE IF NOT EXISTS tenants (
    id TEXT PRIMARY KEY,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS threads (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL DEFAULT 'owner',
    title TEXT NOT NULL,
    title_source TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT
);

CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    role TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    superseded_by TEXT,
    sources_json TEXT NOT NULL DEFAULT '[]',
    sources_total INTEGER NOT NULL DEFAULT 0,
    -- Durable per-thread insertion ordinal. ``id`` is random and nowhere
    -- near chronological, and ``rowid`` can be rewritten by VACUUM, so only
    -- this column can order two messages written in the same clock tick.
    thread_seq INTEGER
);
CREATE INDEX IF NOT EXISTS messages_thread ON messages (thread_id, created_at, id);

CREATE TABLE IF NOT EXISTS blocks (
    message_id TEXT NOT NULL,
    block_index INTEGER NOT NULL,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    PRIMARY KEY (message_id, block_index)
);

CREATE TABLE IF NOT EXISTS events (
    thread_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    ts TEXT NOT NULL,
    PRIMARY KEY (thread_id, seq)
);

CREATE TABLE IF NOT EXISTS turns (
    id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    user_message_id TEXT NOT NULL,
    assistant_message_id TEXT NOT NULL,
    state TEXT NOT NULL,
    reason TEXT,
    started_at TEXT,
    finished_at TEXT,
    budget_json TEXT,
    usage_json TEXT,
    client_turn_id TEXT,
    retry_of TEXT,
    created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS turns_client
    ON turns (thread_id, client_turn_id)
    WHERE client_turn_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS turns_thread ON turns (thread_id, created_at, id);
-- History reads resolve "the turns of this user message" by this pair; it is
-- also what a retry-chain lookup uses, so no read scans the thread's turns.
CREATE INDEX IF NOT EXISTS turns_user ON turns (thread_id, user_message_id);

-- P3-1: the operational run record. It holds counters and ids only; prompt
-- text, message text, tool arguments/results, artifact bytes, and secret
-- values never have a column here.
CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL DEFAULT 'owner',
    thread_id TEXT,
    turn_id TEXT,
    surface TEXT NOT NULL,
    task_type TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    started_at TEXT,
    finished_at TEXT,
    model TEXT NOT NULL DEFAULT '',
    provider TEXT NOT NULL DEFAULT '',
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    cost_usd REAL NOT NULL DEFAULT 0,
    steps INTEGER NOT NULL DEFAULT 0,
    tool_calls INTEGER NOT NULL DEFAULT 0,
    approvals INTEGER NOT NULL DEFAULT 0,
    error_code TEXT,
    retry_of TEXT,
    idempotency_key TEXT
);
CREATE INDEX IF NOT EXISTS runs_tenant ON runs (tenant_id, created_at);
CREATE INDEX IF NOT EXISTS runs_thread ON runs (thread_id, created_at);
-- One run per chat turn; a retry opens a new turn and therefore a new run.
CREATE UNIQUE INDEX IF NOT EXISTS runs_turn
    ON runs (turn_id) WHERE turn_id IS NOT NULL;
-- A replayed idempotency key returns the existing run. The key is scoped to
-- the tenant and thread because a client turn id is per thread.
CREATE UNIQUE INDEX IF NOT EXISTS runs_idempotency
    ON runs (tenant_id, COALESCE(thread_id, ''), idempotency_key)
    WHERE idempotency_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS approvals (
    id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    turn_id TEXT,
    call_id TEXT,
    source TEXT NOT NULL,
    status TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    requested_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    decided_at TEXT,
    consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS approvals_thread ON approvals (thread_id, requested_at);

CREATE TABLE IF NOT EXISTS artifacts (
    handle TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL DEFAULT 'owner',
    thread_id TEXT,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    mime TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    storage_path TEXT NOT NULL,
    created_at TEXT NOT NULL,
    deleted_at TEXT,
    pages INTEGER,
    rows INTEGER
);
CREATE INDEX IF NOT EXISTS artifacts_thread ON artifacts (thread_id, created_at);

-- KEL-24 M4-C: owner device sessions. Only the SHA-256 of the session id is
-- stored; the CSRF half is derived from it with a server-side secret, so no
-- session or CSRF credential is ever written here.
CREATE TABLE IF NOT EXISTS sessions (
    id_hash TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL DEFAULT 'owner',
    label TEXT NOT NULL,
    created_at REAL NOT NULL,
    last_seen REAL NOT NULL,
    expires_at REAL NOT NULL,
    revoked_at REAL
);
CREATE INDEX IF NOT EXISTS sessions_live ON sessions (expires_at);
CREATE INDEX IF NOT EXISTS sessions_seen ON sessions (last_seen);

-- KEL-28 M4-F: per-thread read-only share links. The raw token is never
-- stored; the primary key is its SHA-256. ``snapshot_json`` is the frozen
-- projection materialised at creation, so a share read never joins
-- ``threads`` and can never resolve a different thread. ``owner_id`` is the
-- one column that names the trust boundary (§9 of ADR 0002).
CREATE TABLE IF NOT EXISTS shares (
    token_hash TEXT PRIMARY KEY,
    owner_id TEXT NOT NULL DEFAULT 'owner',
    tenant_id TEXT NOT NULL DEFAULT 'owner',
    thread_id TEXT NOT NULL,
    snapshot_json TEXT NOT NULL,
    snapshot_bytes INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS shares_thread ON shares (thread_id, created_at);
CREATE INDEX IF NOT EXISTS shares_expiry ON shares (expires_at);

-- Aggregate daily share views, keyed by token hash. There is deliberately no
-- per-request row and no viewer identity, IP address, or user agent.
CREATE TABLE IF NOT EXISTS share_views (
    day TEXT NOT NULL,
    token_hash TEXT NOT NULL,
    views INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, token_hash)
);
"""

_ARTIFACT_HANDLE_RE = re.compile(r"artifact:[A-Za-z0-9_-]{8,128}")
#: Public id of a share in the owner's listing (and in a revoke path): the
#: first 16 hex characters of ``sha256(token)``. The API and the store must
#: agree on this width, so the constant lives here.
SHARE_ID_LENGTH = 16
_SHARE_ID_RE = re.compile(rf"^[0-9a-f]{{{SHARE_ID_LENGTH}}}$")
#: One predicate for "this link is live": public resolution and stream
#: liveness share it so a new snapshot GET and an open stream cannot disagree.
#: The parent join makes a soft-deleted thread stop resolving before the sweep.
_SHARE_LIVE_SQL = (
    "FROM shares s JOIN threads t "
    "ON t.id = s.thread_id AND t.tenant_id = s.tenant_id "
    "WHERE s.token_hash = ? AND s.tenant_id = ? "
    "AND s.revoked_at IS NULL AND s.expires_at > ? "
    "AND t.deleted_at IS NULL"
)


def scrub_artifact_handles(text: str) -> str:
    """Replace every artifact handle embedded in free text with a marker.

    Handles are dropped structurally from the share projection, but a user or
    a tool can also type one into a message, a summary, or a citation. Those
    fields are legitimate display text, so they are scrubbed with the same
    pattern the orphan sweep uses rather than passed through.
    """

    return _ARTIFACT_HANDLE_RE.sub("[attachment]", text)


def iso_now(moment: datetime | None = None) -> str:
    """ISO-8601 UTC with a ``Z`` suffix, matching the chat wire format."""

    value = moment or datetime.now(timezone.utc)
    if value.tzinfo is None:
        value = value.replace(tzinfo=timezone.utc)
    return value.astimezone(timezone.utc).isoformat().replace("+00:00", "Z")


def new_id(prefix: str) -> str:
    return f"{prefix}_{uuid.uuid4().hex}"


# Which states may move into a given state. A settled approval is terminal, so
# no writer can reopen it: approve/deny once, consume once (§7.4).
APPROVAL_TRANSITIONS: dict[str, tuple[str, ...]] = {
    "approved": ("pending",),
    "denied": ("pending",),
    "expired": ("pending", "approved"),
    "consumed": ("approved",),
}


@dataclass(frozen=True)
class SkillApprovalExecution:
    """Identity and service clock for an approval that may dispatch a skill."""

    turn_id: str
    tool: str
    arguments_digest: str
    now: Callable[[], datetime]


def _dump(value: Any) -> str:
    return json.dumps(value, default=str, sort_keys=True, separators=(",", ":"))


def _load(value: str | None, default: Any) -> Any:
    if not value:
        return default
    try:
        return json.loads(value)
    except json.JSONDecodeError:  # pragma: no cover - internal invariant
        return default


LIVE_TURN_STATES = ("queued", "running", "stopping")

#: Prompt history is a bounded suffix of the thread, not a reconstruction of
#: it. At most this many prior completed pairs, and at most this many UTF-8
#: bytes of their text, are handed back to the model layer.
HISTORY_PAIR_LIMIT = 8
HISTORY_BYTE_BUDGET = 24 * 1024
#: A single stored block larger than this is never materialized. JSON escaping
#: inflates escaped characters, so the ceiling is twice the byte budget: the
#: policy bound is applied to the decoded text, this is only a read bound.
HISTORY_BLOCK_BYTES = 2 * HISTORY_BYTE_BUDGET
#: Hard ceilings for one read. The candidate window is the newest user
#: messages before the anchor; eligibility is checked only inside it, so a
#: pathological thread cannot turn one history read into a scan of everything.
HISTORY_CANDIDATE_LIMIT = 32
HISTORY_PAIR_BLOCK_LIMIT = 96
HISTORY_ROW_LIMIT = 512
HISTORY_READ_CHARS = 4 * HISTORY_BYTE_BUDGET
#: The two turn reasons that mean "the model answered to its own end". Every
#: other reason (error, budget, cancelled, interrupted) is not a pair a later
#: turn may quote as completed context.
HISTORY_TURN_REASONS = ("stop", "length")
_HISTORY_REASONS_SQL = ", ".join(f"'{reason}'" for reason in HISTORY_TURN_REASONS)

#: One statement answers a history read: the anchor (or nothing), a bounded
#: window of the newest user messages before it, the authoritative completed
#: pair for each, and their exact text blocks. The anchor is verified by the
#: same statement that selects the pairs, so a stale or forged anchor id
#: cannot fall back to the thread's full history.
#:
#: Ordering is ``messages.thread_seq``: the original user message's durable
#: insertion ordinal. A retry reuses that same user message, so a retried turn
#: keeps the chronology of the question, not of the retry's own publication.
#: Within one user message the authoritative turn is the one whose *assistant
#: message* has the greatest ordinal and is not superseded; no ``created_at``,
#: rowid, or UUID ordering is used anywhere.
#:
#: A text block over ``:block_bytes`` is returned as a rejected row (its
#: payload is ``NULL``, its ``block_index`` is not), so the caller can treat the
#: whole pair as a boundary instead of replaying readable siblings, and the
#: oversized bytes never leave SQLite.
#:
#: The compound result has one anchor row (``turn_id`` NULL) so an empty answer
#: and an unusable anchor stay distinguishable, one marker row per pair, and
#: the pair's text blocks. Ordering is newest pair first so the caller can stop
#: at its byte budget without reading the whole thread.
_HISTORY_SQL = f"""
WITH anchor AS (
    SELECT m.id AS message_id, m.thread_seq AS thread_seq,
           m.thread_id AS thread_id
    FROM messages m
    JOIN threads th ON th.id = m.thread_id
    WHERE m.id = :anchor_id
      AND m.thread_id = :thread_id
      AND m.role = 'user'
      -- SQLite columns are dynamically typed: an ordinal is usable only when
      -- it is actually an INTEGER, not merely non-NULL.
      AND typeof(m.thread_seq) = 'integer'
      AND m.superseded_by IS NULL
      AND th.tenant_id = :tenant_id
      AND th.deleted_at IS NULL
      -- The anchor must be the user message of a real turn of this thread
      -- (its own original turn, which a retry keeps), and that turn's
      -- assistant row must belong to it.
      AND EXISTS (
          SELECT 1 FROM turns origin
          WHERE origin.id = m.turn_id
            AND origin.thread_id = m.thread_id
            AND origin.user_message_id = m.id
      )
      AND EXISTS (
          SELECT 1 FROM turns a
          JOIN messages am
            ON am.id = a.assistant_message_id
           AND am.thread_id = a.thread_id
           AND am.turn_id = a.id
          WHERE a.thread_id = m.thread_id AND a.user_message_id = m.id
      )
),
candidates AS (
    SELECT m.id AS user_message_id, m.thread_seq AS user_seq,
           an.thread_seq AS anchor_seq
    FROM messages m
    JOIN anchor an ON an.thread_id = m.thread_id
    WHERE m.role = 'user'
      AND typeof(m.thread_seq) = 'integer'
      AND m.thread_seq < an.thread_seq
      AND m.id <> an.message_id
    ORDER BY m.thread_seq DESC
    LIMIT :candidate_limit
),
pairs AS (
    SELECT t.id AS turn_id,
           u.id AS user_message_id,
           a.id AS assistant_message_id,
           u.thread_seq AS user_seq
    FROM candidates w
    JOIN messages u ON u.id = w.user_message_id AND u.thread_id = :thread_id
    JOIN turns t ON t.thread_id = u.thread_id AND t.user_message_id = u.id
    JOIN messages a
      ON a.id = t.assistant_message_id
     AND a.thread_id = t.thread_id
     AND a.turn_id = t.id
    WHERE t.state = 'finished'
      AND t.reason IN ({_HISTORY_REASONS_SQL})
      AND u.role = 'user' AND u.status = 'complete'
      AND typeof(u.thread_seq) = 'integer'
      AND u.superseded_by IS NULL
      AND a.role = 'assistant' AND a.status = 'complete'
      AND a.superseded_by IS NULL
      -- The answer's ordinal must be known, strictly after the question it
      -- answers, and strictly before the current anchor: no unknown
      -- chronology and no answer published after this question was asked.
      AND typeof(a.thread_seq) = 'integer'
      AND a.thread_seq > u.thread_seq
      AND a.thread_seq < w.anchor_seq
      -- The user row's own turn must be a real turn of this thread that
      -- claims it. A retry keeps this link to the original turn, so this
      -- passes for a legitimate retry and fails for a forged or dangling one.
      AND EXISTS (
          SELECT 1 FROM turns origin
          WHERE origin.id = u.turn_id
            AND origin.thread_id = u.thread_id
            AND origin.user_message_id = u.id
      )
      -- Authoritative pair for this user message: the newest non-superseded
      -- assistant ordinal, never an id or timestamp tie-break. ``CROSS JOIN``
      -- fixes the join order: the retry chain is looked up by
      -- ``(thread_id, user_message_id)`` and each candidate assistant by its
      -- primary key, instead of scanning messages after this ordinal.
      AND NOT EXISTS (
          SELECT 1 FROM turns newer
          CROSS JOIN messages na ON na.id = newer.assistant_message_id
          WHERE newer.thread_id = t.thread_id
            AND newer.user_message_id = t.user_message_id
            AND na.superseded_by IS NULL
            AND na.thread_seq > a.thread_seq
      )
    GROUP BY u.id
    ORDER BY u.thread_seq DESC
)
SELECT NULL AS turn_id,
       an.message_id AS user_message_id,
       NULL AS assistant_message_id,
       an.thread_seq AS user_seq,
       0 AS is_assistant,
       NULL AS block_index,
       NULL AS payload_json,
       0 AS rejected
FROM anchor an
UNION ALL
SELECT p.turn_id, p.user_message_id, p.assistant_message_id, p.user_seq,
       0, NULL, NULL, 0
FROM pairs p
UNION ALL
SELECT p.turn_id, p.user_message_id, p.assistant_message_id, p.user_seq,
       0, b.block_index,
       CASE WHEN typeof(b.payload_json) = 'text'
                 AND length(CAST(b.payload_json AS BLOB)) <= :block_bytes
            THEN b.payload_json ELSE NULL END,
       CASE WHEN typeof(b.payload_json) = 'text'
                 AND length(CAST(b.payload_json AS BLOB)) <= :block_bytes
            THEN 0 ELSE 1 END
FROM pairs p
JOIN blocks b ON b.message_id = p.user_message_id
WHERE b.kind = 'text'
UNION ALL
SELECT p.turn_id, p.user_message_id, p.assistant_message_id, p.user_seq,
       1, b.block_index,
       CASE WHEN typeof(b.payload_json) = 'text'
                 AND length(CAST(b.payload_json AS BLOB)) <= :block_bytes
            THEN b.payload_json ELSE NULL END,
       CASE WHEN typeof(b.payload_json) = 'text'
                 AND length(CAST(b.payload_json AS BLOB)) <= :block_bytes
            THEN 0 ELSE 1 END
FROM pairs p
JOIN blocks b ON b.message_id = p.assistant_message_id
WHERE b.kind = 'text'
-- ``user_message_id`` only breaks a tie between damaged rows that share an
-- ordinal, so two pairs can never interleave; it is identity, not chronology.
ORDER BY user_seq DESC, user_message_id, is_assistant, block_index
LIMIT :row_limit_plus_one
"""


def _history_text_block(payload: Any) -> str | None:
    """Decode one stored TEXT block payload strictly, or return ``None``.

    Only an exact ``{"type": "text", "text": <str>}`` object held in an actual
    TEXT value is usable; the SQL returns a row stored under any other storage
    class (BLOB, INTEGER, NULL) as rejected, so it is never copied here.
    A malformed payload, a payload nested deeply enough to exhaust the decoder,
    a non-object, a non-text type, a non-string text, or text that cannot be
    encoded as UTF-8 (an escaped lone surrogate) all resolve to ``None`` so the
    caller can treat the pair as a boundary. The exceptions are scoped to the
    decoder's own failure modes; anything else is a bug and propagates.
    """

    if not isinstance(payload, str):
        return None
    try:
        block = json.loads(payload)
        if not isinstance(block, dict) or block.get("type") != "text":
            return None
        text = block.get("text")
        if not isinstance(text, str):
            return None
        text.encode("utf-8")
    except (ValueError, TypeError, RecursionError):
        # JSONDecodeError and Unicode errors are ValueErrors.
        return None
    return text


#: P3-1: the frozen status vocabulary (contract §3). Non-terminal statuses are
#: ``queued``, ``running``, ``awaiting_approval``, and ``stopping``; a run has
#: exactly one terminal record.
RUN_STATUSES = (
    "queued",
    "running",
    "awaiting_approval",
    "stopping",
    "completed",
    "failed",
    "cancelled",
    "interrupted",
)
RUN_TERMINAL_STATUSES = frozenset(
    {"completed", "failed", "cancelled", "interrupted"}
)

#: The run columns, in the contract's field order. Every read and write below
#: uses this list, so no content field can be added by accident.
_RUN_COLUMNS = (
    "run_id",
    "tenant_id",
    "thread_id",
    "turn_id",
    "surface",
    "task_type",
    "status",
    "created_at",
    "updated_at",
    "started_at",
    "finished_at",
    "model",
    "provider",
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "cost_usd",
    "steps",
    "tool_calls",
    "approvals",
    "error_code",
    "retry_of",
    "idempotency_key",
)

#: Columns a transition may write. The identity of a run (id, tenant, thread,
#: turn) and ``created_at`` are immutable; only execution state changes here.
_RUN_UPDATE_COLUMNS = tuple(
    column
    for column in _RUN_COLUMNS
    if column not in {"run_id", "tenant_id", "thread_id", "turn_id", "created_at"}
)

_RUN_INT_COLUMNS = (
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "steps",
    "tool_calls",
    "approvals",
)

#: A caller that tries to put conversation content into a run is refused rather
#: than silently stripped: the read model's exclusions are structural.
_RUN_FORBIDDEN_KEYS = frozenset(
    {
        "prompt",
        "prompt_text",
        "text",
        "message_text",
        "messages",
        "blocks",
        "tool_arguments",
        "tool_results",
        "provider_response_body",
        "api_key",
        "secret_values",
        "headers",
        "cookies",
    }
)

#: Tables that carry the tenant boundary. They are created with the column in
#: ``_SCHEMA``; existing databases get it through the additive migration below.
_TENANT_TABLES = ("threads", "artifacts", "shares", "sessions")


class ThreadBusyError(RuntimeError):
    """A purge found a live turn in the thread and aborted before deleting.

    Raised from inside :meth:`ChatStore.purge_thread`'s transaction, so the
    row check and the deletes are one atomic decision: either the thread is
    quiet and everything goes, or nothing goes and the caller retries. The
    service maps this to ``409 turn_in_progress``.
    """

    def __init__(self, thread_id: str, turn_ids: Sequence[str]):
        self.thread_id = thread_id
        self.turn_ids = list(turn_ids)
        super().__init__(
            f"thread {thread_id} still has live turns: {', '.join(self.turn_ids)}"
        )


class ThreadGoneError(RuntimeError):
    """A write was aimed at a thread that no longer exists.

    :meth:`ChatStore.share_create` re-checks the parent inside its own write
    transaction: the conditional ``INSERT ... WHERE EXISTS`` inserts nothing
    when the thread was purged (by another process on the same file) after the
    caller read it. The API maps this to the ordinary ``404 unknown_thread``;
    the store never keeps an orphan share row.
    """

    def __init__(self, thread_id: str):
        self.thread_id = thread_id
        super().__init__(f"thread {thread_id} is gone")


class ChatStore:
    """Threads, messages, events, turns, approvals, and artifact metadata."""

    def __init__(
        self,
        path: str | Path,
        *,
        now: Callable[[], datetime] | None = None,
        audit: AuditLog | None = None,
    ):
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self._now = now or (lambda: datetime.now(timezone.utc))
        self._audit = audit
        self._lock = threading.RLock()
        self._transaction_local = threading.local()
        self._depth = 0
        self._conn = sqlite3.connect(
            str(self.path), check_same_thread=False, isolation_level=None
        )
        self._conn.row_factory = sqlite3.Row
        self._conn.execute("PRAGMA journal_mode=WAL")
        self._conn.execute("PRAGMA synchronous=FULL")
        self._conn.execute("PRAGMA foreign_keys=ON")
        self._conn.executescript(_SCHEMA)
        self._migrate_tenant_columns()
        self._migrate_runs_table()
        self._migrate_message_order()
        try:
            os.chmod(self.path, 0o600)
        except OSError:  # pragma: no cover - platform dependent
            pass

    # -- audit (KEL-29) ------------------------------------------------------

    def _record_audit(self, event: str, **fields: Any) -> None:
        """Audit without ever failing a store call, mirroring the service.

        Rows are content-free by construction: fixed labels plus a hash
        prefix or a count. The raw session id, the device label, and any
        cookie value are never passed here.
        """

        if self._audit is None:
            return
        try:
            self._audit.record(event, **fields)
        except Exception:  # noqa: BLE001 - a full disk must not fail a revoke
            return

    # -- tenant migration (P2-1) -------------------------------------------

    def _migrate_tenant_columns(self) -> None:
        """Add ``tenant_id`` to pre-P2-1 tables and backfill it to ``owner``.

        ``CREATE TABLE IF NOT EXISTS`` never changes an existing table, so an
        installed database keeps its old shape until this runs. SQLite fills an
        added ``NOT NULL`` column with its default for every existing row; the
        explicit ``UPDATE`` is the idempotent backfill and also repairs a row
        written by an older build with a blank value. The statement is a no-op
        once every row is scoped.
        """

        for table in _TENANT_TABLES:
            columns = {
                str(row["name"])
                for row in self._conn.execute(f"PRAGMA table_info({table})")
            }
            if "tenant_id" not in columns:
                self._conn.execute(
                    f"ALTER TABLE {table} ADD COLUMN tenant_id TEXT NOT NULL "
                    f"DEFAULT '{OWNER_TENANT_ID}'"
                )
            self._conn.execute(
                f"UPDATE {table} SET tenant_id = ? "
                "WHERE tenant_id IS NULL OR tenant_id = ''",
                (OWNER_TENANT_ID,),
            )
        self._conn.execute(
            "INSERT OR IGNORE INTO tenants (id, created_at) VALUES (?, ?)",
            (OWNER_TENANT_ID, self._now_iso()),
        )

    def _migrate_runs_table(self) -> None:
        """Bring a pre-P3-1 database's ``runs`` table to the frozen shape.

        ``CREATE TABLE IF NOT EXISTS`` never changes an existing table. The
        table is new in P3-1, so a normal database already has every column;
        this pass only repairs a partially-created development table and is a
        no-op afterwards. Only additive columns are possible: removing or
        reordering a column is a contract change.
        """

        definitions: dict[str, str] = {
            "run_id": "TEXT",
            "tenant_id": "TEXT NOT NULL DEFAULT 'owner'",
            "thread_id": "TEXT",
            "turn_id": "TEXT",
            "surface": "TEXT NOT NULL DEFAULT 'web'",
            "task_type": "TEXT NOT NULL DEFAULT 'chat'",
            "status": "TEXT NOT NULL DEFAULT 'queued'",
            "created_at": "TEXT NOT NULL DEFAULT ''",
            "updated_at": "TEXT NOT NULL DEFAULT ''",
            "started_at": "TEXT",
            "finished_at": "TEXT",
            "model": "TEXT NOT NULL DEFAULT ''",
            "provider": "TEXT NOT NULL DEFAULT ''",
            "input_tokens": "INTEGER NOT NULL DEFAULT 0",
            "output_tokens": "INTEGER NOT NULL DEFAULT 0",
            "total_tokens": "INTEGER NOT NULL DEFAULT 0",
            "cost_usd": "REAL NOT NULL DEFAULT 0",
            "steps": "INTEGER NOT NULL DEFAULT 0",
            "tool_calls": "INTEGER NOT NULL DEFAULT 0",
            "approvals": "INTEGER NOT NULL DEFAULT 0",
            "error_code": "TEXT",
            "retry_of": "TEXT",
            "idempotency_key": "TEXT",
        }
        columns = {
            str(row["name"])
            for row in self._conn.execute("PRAGMA table_info(runs)")
        }
        for column in _RUN_COLUMNS:
            if column not in columns:
                self._conn.execute(
                    f"ALTER TABLE runs ADD COLUMN {column} {definitions[column]}"
                )
        self._conn.execute(
            "UPDATE runs SET tenant_id = ? "
            "WHERE tenant_id IS NULL OR tenant_id = ''",
            (OWNER_TENANT_ID,),
        )

    def _migrate_message_order(self) -> None:
        """Add and backfill the durable per-thread message ordinal.

        ``messages.id`` is a random key and ``rowid`` may be rewritten by
        ``VACUUM``, so neither can order two messages written in one clock
        tick. ``thread_seq`` is a per-thread counter assigned at insert; it is
        ordinary column data, so it survives VACUUM, WAL checkpoints, and a
        reopen, and it stays the original user turn's ordinal when a retry
        reuses that user message.

        A database written before this column existed is upgraded here, once:
        the backfill prefers the ``message_created`` event for each message,
        because that event was appended in the same transaction as the insert
        and its per-thread ``seq`` *is* the insertion order this ordinal
        preserves. A row without such an event (a fixture written around the
        service, or an ancient database) falls back to ``created_at`` and then
        rowid, the only evidence left for it. Rowid is read once, during this
        migration, and never again.

        This is a one-time pass whose cost is bounded by the database size, not
        by a turn: ``ALTER``, backfill, and index commit in one transaction, so
        a failure leaves the old schema untouched, and an already-migrated
        database takes no write lock. Rows written later with a NULL ordinal — a
        downgraded writer, or a raw insert — are not reconstructed by any read
        (see :meth:`history_pairs`); nothing silently renumbers them.
        """

        columns = {
            str(row["name"])
            for row in self._conn.execute("PRAGMA table_info(messages)")
        }
        indexes = {
            str(row["name"])
            for row in self._conn.execute("PRAGMA index_list(messages)")
        }
        if "thread_seq" not in columns or "messages_thread_seq" not in indexes:
            with self.transaction():
                # Re-read inside the write transaction: another process on the
                # same file may have migrated between the check and this lock.
                columns = {
                    str(row["name"])
                    for row in self._conn.execute("PRAGMA table_info(messages)")
                }
                if "thread_seq" not in columns:
                    self._conn.execute(
                        "ALTER TABLE messages ADD COLUMN thread_seq INTEGER"
                    )
                    self._backfill_message_order()
                self._conn.execute(
                    "CREATE INDEX IF NOT EXISTS messages_thread_seq "
                    "ON messages (thread_id, thread_seq)"
                )

    def _backfill_message_order(self) -> None:
        """Number the existing messages of every thread, oldest first."""

        thread_ids = [
            str(row["thread_id"])
            for row in self._conn.execute(
                "SELECT DISTINCT thread_id FROM messages"
            ).fetchall()
        ]
        for thread_id in thread_ids:
            published: dict[str, int] = {}
            for row in self._conn.execute(
                "SELECT seq, payload_json FROM events "
                "WHERE thread_id = ? AND type = 'message_created'",
                (thread_id,),
            ).fetchall():
                payload = _load(row["payload_json"], {})
                message = (
                    payload.get("message") if isinstance(payload, dict) else None
                )
                message_id = (
                    message.get("id") if isinstance(message, dict) else None
                )
                if isinstance(message_id, str):
                    published.setdefault(message_id, int(row["seq"]))
            ids = [
                str(row["id"])
                for row in self._conn.execute(
                    "SELECT id FROM messages WHERE thread_id = ? "
                    "ORDER BY created_at, rowid",
                    (thread_id,),
                ).fetchall()
            ]
            # Published rows by their event order; anything unpublished keeps
            # the created_at/rowid order at the end of the thread.
            ordered = sorted(
                enumerate(ids),
                key=lambda item: (
                    item[1] not in published,
                    published.get(item[1], 0),
                    item[0],
                ),
            )
            self._conn.executemany(
                "UPDATE messages SET thread_seq = ? WHERE id = ?",
                [
                    (index, message_id)
                    for index, (_position, message_id) in enumerate(ordered, 1)
                ],
            )

    # -- lifecycle ---------------------------------------------------------

    def close(self) -> None:
        with self._lock:
            self._conn.close()

    def vacuum(self) -> bool:
        """Reclaim free pages after a bulk delete.

        ``VACUUM`` is a whole-database rewrite, so it runs only when this call
        owns the outermost transaction. A caller already inside
        :meth:`transaction` must commit first and vacuum afterwards; in that
        case this is a no-op and returns ``False``.
        """

        with self._lock:
            if self._depth:
                return False
            try:
                self._conn.execute("VACUUM")
            except sqlite3.OperationalError:  # pragma: no cover - busy reader
                return False
            try:
                # A WAL keeps the pre-vacuum pages alive until it is
                # checkpointed; truncate it so the file on disk actually
                # shrinks. Another reader can defer this, never fail a delete.
                self._conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            except sqlite3.OperationalError:  # pragma: no cover - busy reader
                pass
            return True

    def __enter__(self) -> "ChatStore":
        return self

    def __exit__(self, *exc_info: object) -> None:
        self.close()

    def require_no_current_transaction(self) -> None:
        """Reject nested projection before taking a lock ordered above the store."""

        # Neither take the store lock nor inspect another thread's _depth here.
        if getattr(self._transaction_local, "active", False):
            raise RuntimeError("an outermost write transaction is required")

    @contextmanager
    def transaction(self, *, require_outermost: bool = False) -> Iterator[None]:
        """Share an active outer write unless the caller must own its commit."""

        with self._lock:
            if self._depth:
                if not self._conn.in_transaction:
                    raise RuntimeError("outer write transaction has already rolled back")
                if require_outermost:
                    raise RuntimeError("an outermost write transaction is required")
                self._depth += 1
                try:
                    yield
                finally:
                    self._depth -= 1
                return
            try:
                with self._sqlite_transaction("BEGIN IMMEDIATE"):
                    self._depth = 1
                    yield
            finally:
                self._depth = 0

    @contextmanager
    def _sqlite_transaction(self, begin: str) -> Iterator[None]:
        """Own one SQLite transaction while the caller holds the lock."""
        if self._depth or self._conn.in_transaction:
            raise RuntimeError("cannot start a nested SQLite transaction")
        self._transaction_local.active = True
        try:
            self._conn.execute(begin)
            yield
            self._conn.execute("COMMIT")
        except BaseException:
            # COMMIT can fail without ending the transaction; other errors
            # can already have rolled it back. Preserve the primary error.
            if self._conn.in_transaction:
                with suppress(sqlite3.Error):
                    self._conn.execute("ROLLBACK")
            raise
        finally:
            self._transaction_local.active = False

    def _now_iso(self) -> str:
        return iso_now(self._now())

    def now_iso(self) -> str:
        """The store clock as the ISO string every share comparison uses."""

        return self._now_iso()

    # -- threads -----------------------------------------------------------

    def create_thread(
        self,
        *,
        title: str | None = None,
        title_source: str = "auto",
        thread_id: str | None = None,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> dict[str, Any]:
        tenant = validate_tenant_id(tenant_id)
        thread_id = thread_id or new_id("ses")
        now = self._now_iso()
        clean_title = (title or "").strip() or "New chat"
        with self.transaction():
            self._conn.execute(
                "INSERT INTO threads "
                "(id, tenant_id, title, title_source, created_at, updated_at) "
                "VALUES (?, ?, ?, ?, ?, ?)",
                (thread_id, tenant, clean_title, title_source, now, now),
            )
        return self.get_thread(thread_id, tenant_id=tenant)  # type: ignore[return-value]

    def get_thread(
        self, thread_id: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM threads WHERE id = ? AND tenant_id = ? "
                "AND deleted_at IS NULL",
                (thread_id, tenant_id),
            ).fetchone()
            if row is None:
                return None
            return self._thread_record(row)

    def thread_exists(
        self, thread_id: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> bool:
        """Whether the live row exists, without materializing the thread.

        The filter is the same live filter as :meth:`get_thread`: tenant,
        id and ``deleted_at IS NULL``. Streams call this per frame, so it is a
        boolean ``SELECT 1`` and never reads the summary or its blocks.
        """

        with self._lock:
            row = self._conn.execute(
                "SELECT 1 FROM threads WHERE id = ? AND tenant_id = ? "
                "AND deleted_at IS NULL LIMIT 1",
                (thread_id, tenant_id),
            ).fetchone()
        return row is not None

    def touch_thread(
        self,
        thread_id: str,
        *,
        title: str | None = None,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> None:
        now = self._now_iso()
        with self.transaction():
            if title is not None:
                self._conn.execute(
                    "UPDATE threads SET title = ?, title_source = 'user', updated_at = ? "
                    "WHERE id = ? AND tenant_id = ?",
                    (title, now, thread_id, tenant_id),
                )
            else:
                self._conn.execute(
                    "UPDATE threads SET updated_at = ? "
                    "WHERE id = ? AND tenant_id = ?",
                    (now, thread_id, tenant_id),
                )

    def set_auto_title(
        self, thread_id: str, title: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> bool:
        """Set the title only while it is still auto-generated."""

        with self.transaction():
            cursor = self._conn.execute(
                "UPDATE threads SET title = ?, updated_at = ? "
                "WHERE id = ? AND tenant_id = ? AND title_source = 'auto' "
                "AND deleted_at IS NULL",
                (title, self._now_iso(), thread_id, tenant_id),
            )
            return cursor.rowcount > 0

    def rename_thread(
        self, thread_id: str, title: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any] | None:
        with self.transaction():
            cursor = self._conn.execute(
                "UPDATE threads SET title = ?, title_source = 'user', updated_at = ? "
                "WHERE id = ? AND tenant_id = ? AND deleted_at IS NULL",
                (title, self._now_iso(), thread_id, tenant_id),
            )
            if cursor.rowcount == 0:
                return None
        return self.get_thread(thread_id, tenant_id=tenant_id)

    def soft_delete_thread(
        self, thread_id: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> bool:
        with self.transaction():
            cursor = self._conn.execute(
                "UPDATE threads SET deleted_at = ?, updated_at = ? "
                "WHERE id = ? AND tenant_id = ? AND deleted_at IS NULL",
                (self._now_iso(), self._now_iso(), thread_id, tenant_id),
            )
            return cursor.rowcount > 0

    def list_threads(
        self,
        *,
        limit: int = 50,
        cursor: str | None = None,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> tuple[list[dict[str, Any]], str | None]:
        limit = max(1, min(int(limit), 100))
        params: list[Any] = [tenant_id]
        where = "tenant_id = ? AND deleted_at IS NULL"
        if cursor:
            marker = _decode_cursor(cursor)
            if marker is not None:
                where += " AND (updated_at < ? OR (updated_at = ? AND id < ?))"
                params.extend([marker[0], marker[0], marker[1]])
        with self._lock:
            rows = self._conn.execute(
                f"SELECT * FROM threads WHERE {where} "
                "ORDER BY updated_at DESC, id DESC LIMIT ?",
                (*params, limit + 1),
            ).fetchall()
            has_more = len(rows) > limit
            rows = rows[:limit]
            threads = [self._thread_record(row) for row in rows]
        next_cursor = None
        if has_more and rows:
            next_cursor = _encode_cursor(rows[-1]["updated_at"], rows[-1]["id"])
        return threads, next_cursor

    def _thread_record(self, row: sqlite3.Row) -> dict[str, Any]:
        thread_id = row["id"]
        active = self._conn.execute(
            "SELECT id FROM turns WHERE thread_id = ? "
            "AND state IN ('queued', 'running', 'stopping') LIMIT 1",
            (thread_id,),
        ).fetchone()
        count = self._conn.execute(
            "SELECT COUNT(*) AS n FROM messages WHERE thread_id = ?", (thread_id,)
        ).fetchone()["n"]
        preview = ""
        last = self._conn.execute(
            "SELECT id FROM messages WHERE thread_id = ? "
            "ORDER BY created_at DESC, id DESC LIMIT 1",
            (thread_id,),
        ).fetchone()
        if last is not None:
            blocks = self.get_blocks(last["id"])
            for block in reversed(blocks):
                if block.get("type") == "text" and block.get("text"):
                    preview = " ".join(str(block["text"]).split())[:80]
                    break
        return {
            "id": thread_id,
            "tenant_id": row["tenant_id"],
            "title": row["title"],
            "title_source": row["title_source"],
            "created_at": row["created_at"],
            "updated_at": row["updated_at"],
            "last_message_preview": preview,
            "message_count": count,
            "active_turn_id": active["id"] if active is not None else None,
        }

    # -- messages ----------------------------------------------------------

    def create_message(
        self,
        *,
        thread_id: str,
        turn_id: str,
        role: str,
        status: str,
        blocks: Sequence[Mapping[str, Any]] = (),
        message_id: str | None = None,
    ) -> dict[str, Any]:
        message_id = message_id or new_id("msg")
        now = self._now_iso()
        with self.transaction():
            thread_seq = int(
                self._conn.execute(
                    "SELECT COALESCE(MAX(thread_seq), 0) + 1 AS next "
                    "FROM messages WHERE thread_id = ?",
                    (thread_id,),
                ).fetchone()["next"]
            )
            self._conn.execute(
                "INSERT INTO messages (id, thread_id, turn_id, role, status, "
                "created_at, updated_at, thread_seq) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    message_id,
                    thread_id,
                    turn_id,
                    role,
                    status,
                    now,
                    now,
                    thread_seq,
                ),
            )
            self._write_blocks(message_id, blocks)
        return self.get_message(message_id)  # type: ignore[return-value]

    def get_message(self, message_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM messages WHERE id = ?", (message_id,)
            ).fetchone()
            if row is None:
                return None
            return self._message_record(row)

    def get_original_user_message(
        self,
        message_id: str,
        thread_id: str,
        *,
        tenant_id: str = OWNER_TENANT_ID,
        turn_id: str | None = None,
    ) -> dict[str, Any] | None:
        """A user message only when its live thread scope and turn binding hold.

        The message id, live thread id, tenant, and user role are qualified in
        one statement, and the message must be the ``user_message_id`` of its
        own turn in the same thread. Blocks are materialized only after that
        row exists, so an out-of-scope or corrupt reference cannot select
        another thread's, another tenant's, or an assistant's content.

        A normal send replay passes ``turn_id`` to require the exact owning
        turn. A retry omits it because the retry turn intentionally reuses the
        original user message; the binding check still requires that message
        to be the original turn's user message.
        """

        sql = (
            "SELECT m.* FROM messages m "
            "JOIN threads t ON t.id = m.thread_id "
            "WHERE m.id = ? AND m.thread_id = ? AND m.role = 'user' "
            "AND t.tenant_id = ? AND t.deleted_at IS NULL "
            "AND EXISTS (SELECT 1 FROM turns owner "
            "WHERE owner.id = m.turn_id "
            "AND owner.thread_id = m.thread_id "
            "AND owner.user_message_id = m.id)"
        )
        params: list[Any] = [message_id, thread_id, tenant_id]
        if turn_id is not None:
            sql += " AND m.turn_id = ?"
            params.append(turn_id)
        with self._lock:
            row = self._conn.execute(sql, params).fetchone()
        return self._message_record(row) if row is not None else None

    def _message_record(self, row: sqlite3.Row) -> dict[str, Any]:
        return {
            "id": row["id"],
            "thread_id": row["thread_id"],
            "turn_id": row["turn_id"],
            "role": row["role"],
            "status": row["status"],
            "created_at": row["created_at"],
            "updated_at": row["updated_at"],
            "superseded_by": row["superseded_by"],
            "blocks": self.get_blocks(row["id"]),
            "sources": _load(row["sources_json"], []),
            "sources_total": row["sources_total"],
        }

    def update_message(
        self,
        message_id: str,
        *,
        status: str | None = None,
        superseded_by: str | None = None,
        blocks: Sequence[Mapping[str, Any]] | None = None,
        sources: Sequence[Mapping[str, Any]] | None = None,
        sources_total: int | None = None,
    ) -> None:
        now = self._now_iso()
        with self.transaction():
            if status is not None:
                self._conn.execute(
                    "UPDATE messages SET status = ?, updated_at = ? WHERE id = ?",
                    (status, now, message_id),
                )
            if superseded_by is not None:
                self._conn.execute(
                    "UPDATE messages SET superseded_by = ?, updated_at = ? WHERE id = ?",
                    (superseded_by, now, message_id),
                )
            if blocks is not None:
                self._write_blocks(message_id, blocks)
                self._conn.execute(
                    "UPDATE messages SET updated_at = ? WHERE id = ?", (now, message_id)
                )
            if sources is not None:
                total = sources_total if sources_total is not None else len(sources)
                self._conn.execute(
                    "UPDATE messages SET sources_json = ?, sources_total = ?, "
                    "updated_at = ? WHERE id = ?",
                    (_dump(list(sources)), total, now, message_id),
                )

    def _write_blocks(
        self, message_id: str, blocks: Sequence[Mapping[str, Any]]
    ) -> None:
        self._conn.execute("DELETE FROM blocks WHERE message_id = ?", (message_id,))
        for index, block in enumerate(blocks):
            self._conn.execute(
                "INSERT INTO blocks (message_id, block_index, kind, payload_json) "
                "VALUES (?, ?, ?, ?)",
                (message_id, index, str(block.get("type", "unknown")), _dump(block)),
            )

    def get_blocks(self, message_id: str) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._conn.execute(
                "SELECT payload_json FROM blocks WHERE message_id = ? "
                "ORDER BY block_index",
                (message_id,),
            ).fetchall()
        return [_load(row["payload_json"], {}) for row in rows]

    def list_messages(
        self,
        thread_id: str,
        *,
        limit: int = 50,
        before: str | None = None,
    ) -> tuple[list[dict[str, Any]], bool]:
        limit = max(1, min(int(limit), 100))
        params: list[Any] = [thread_id]
        clause = ""
        with self._lock:
            if before:
                marker = self._conn.execute(
                    "SELECT created_at, id FROM messages WHERE id = ? AND thread_id = ?",
                    (before, thread_id),
                ).fetchone()
                if marker is not None:
                    clause = " AND (created_at < ? OR (created_at = ? AND id < ?))"
                    params.extend([marker["created_at"], marker["created_at"], marker["id"]])
            rows = self._conn.execute(
                "SELECT * FROM messages WHERE thread_id = ?" + clause +
                " ORDER BY created_at DESC, id DESC LIMIT ?",
                (*params, limit + 1),
            ).fetchall()
        has_more = len(rows) > limit
        rows = rows[:limit]
        messages = [self._message_record(row) for row in reversed(rows)]
        return messages, has_more

    # -- prompt history ----------------------------------------------------

    def history_pairs(
        self,
        thread_id: str,
        *,
        user_message_id: str,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> list[dict[str, Any]] | None:
        """The bounded, oldest-first suffix of completed prior pairs.

        A pair is one ``user`` message and the ``assistant`` message of the
        same finished turn, in the same live thread of the same tenant, ordered
        by the *original* user message's ``thread_seq``. Selection is
        newest-first so the byte budget keeps the most recent context; the
        return value is oldest-first, ready to prepend to a new prompt.

        Only exact ``text`` blocks are read: tool calls, approvals,
        attachments, cards, sources, and every other block kind are never
        materialized, and no public message snapshot is rebuilt here. A pair
        that cannot be reconstructed exactly (a rejected or oversized text
        block, a malformed or non-UTF-8 payload, an empty side) is a boundary:
        it and everything older than it are dropped rather than submitting a
        partial or unpaired message.

        The search is bounded before eligibility: only the newest
        ``HISTORY_CANDIDATE_LIMIT`` user messages before the anchor are
        considered, so a thread full of failed turns does not make this read
        scan the whole conversation. Older valid pairs beyond that window are
        deliberately not recovered.

        A row whose ``thread_seq`` is NULL — written by a build that predates
        the column, or by a downgraded writer after it — is not reconstructable
        and is excluded (as an anchor it makes the whole read ``None``). No
        order is invented for it; a future backfill would have to assign one
        explicitly.

        ``None`` means the anchor itself is unusable — unknown message, not a
        user message, no turn claims it, another tenant's thread, a deleted
        thread, or an ordinal-less row. It is never a fallback to the thread's
        full history; ``[]`` is the answer for a usable anchor with no prior
        pairs. The read never writes: it copies a bounded raw window under the
        lock, closes the statement, and decodes outside it so no JSON work
        happens while writers wait.
        """

        row_limit = HISTORY_ROW_LIMIT
        with self._lock:
            cursor = self._conn.execute(
                _HISTORY_SQL,
                {
                    "anchor_id": user_message_id,
                    "thread_id": thread_id,
                    "tenant_id": tenant_id,
                    "candidate_limit": HISTORY_CANDIDATE_LIMIT,
                    "block_bytes": HISTORY_BLOCK_BYTES,
                    "row_limit_plus_one": row_limit + 1,
                },
            )
            raw: list[tuple[Any, ...]] = []
            read_chars = 0
            char_cut = False
            try:
                for row in cursor:
                    payload = row["payload_json"]
                    if payload is not None:
                        read_chars += len(payload)
                        if read_chars > HISTORY_READ_CHARS:
                            # The row that crossed the bound is not copied, and
                            # the pair it belonged to may now be incomplete.
                            char_cut = True
                            break
                    raw.append(
                        (
                            row["turn_id"],
                            row["user_message_id"],
                            row["assistant_message_id"],
                            row["user_seq"],
                            row["is_assistant"],
                            row["block_index"],
                            row["payload_json"],
                            row["rejected"],
                        )
                    )
            finally:
                # A reader that stopped at a ceiling must release its statement
                # before the shared connection is handed to a writer.
                cursor.close()

        # Fetching one extra row distinguishes "the statement ended exactly at
        # the limit with a complete pair" from "the stream was cut mid-pair".
        overflow = len(raw) > row_limit
        extra = raw[row_limit] if overflow else None
        window = raw[:row_limit]

        anchor_seen = False
        groups: list[dict[str, Any]] = []
        first_at_seq: dict[Any, int] = {}
        duplicate_cut: int | None = None
        for (
            turn_id,
            pair_user_id,
            pair_assistant_id,
            user_seq,
            is_assistant,
            block_index,
            payload,
            rejected,
        ) in window:
            if turn_id is None:
                anchor_seen = True
                continue
            if not groups or pair_user_id != groups[-1]["user_message_id"]:
                if user_seq in first_at_seq:
                    # Two user messages share one ordinal (only a damaged row
                    # can): the chronology is unknown from the first of them
                    # back, so nothing at or older than that ordinal is used.
                    duplicate_cut = first_at_seq[user_seq]
                    break
                first_at_seq[user_seq] = len(groups)
                groups.append(
                    {
                        "turn_id": turn_id,
                        "user_message_id": pair_user_id,
                        "assistant_message_id": pair_assistant_id,
                        "user_parts": [],
                        "assistant_parts": [],
                        "blocks": 0,
                        "readable": True,
                    }
                )
            group = groups[-1]
            if block_index is None:
                continue
            if rejected:
                # An oversized, non-TEXT or corrupt stored block: the pair
                # cannot be reconstructed, and its readable siblings must not
                # be used.
                group["readable"] = False
                continue
            text = _history_text_block(payload)
            if text is None:
                group["readable"] = False
                continue
            group["blocks"] += 1
            if group["blocks"] > HISTORY_PAIR_BLOCK_LIMIT:
                group["readable"] = False
                continue
            if is_assistant:
                group["assistant_parts"].append(text)
            else:
                group["user_parts"].append(text)

        if duplicate_cut is not None:
            groups = groups[:duplicate_cut]
        if char_cut and groups:
            groups.pop()
        if overflow and extra is not None and groups:
            # Only the pair the extra row belongs to is provably incomplete.
            if extra[1] == groups[-1]["user_message_id"]:
                groups.pop()

        selected: list[dict[str, Any]] = []
        remaining = HISTORY_BYTE_BUDGET
        for group in groups:
            if not group["readable"]:
                break
            user_text = "\n\n".join(group["user_parts"])
            assistant_text = "\n\n".join(group["assistant_parts"])
            if not user_text.strip() or not assistant_text.strip():
                break
            size = len(user_text.encode("utf-8")) + len(
                assistant_text.encode("utf-8")
            )
            if size > remaining:
                break
            selected.append(
                {
                    "turn_id": group["turn_id"],
                    "user_message_id": group["user_message_id"],
                    "assistant_message_id": group["assistant_message_id"],
                    "user_text": user_text,
                    "assistant_text": assistant_text,
                    # The exact stored block texts with no projection separator,
                    # so a known-value scan also sees a value split across two
                    # blocks by an interleaved card.
                    "seam_text": "".join(
                        group["user_parts"] + group["assistant_parts"]
                    ),
                }
            )
            remaining -= size
            if len(selected) >= HISTORY_PAIR_LIMIT:
                break
        if not anchor_seen:
            return None
        return list(reversed(selected))

    # -- turns -------------------------------------------------------------

    def create_turn(
        self,
        *,
        thread_id: str,
        user_message_id: str,
        assistant_message_id: str,
        client_turn_id: str | None,
        budget: Mapping[str, Any],
        retry_of: str | None = None,
        turn_id: str | None = None,
    ) -> dict[str, Any]:
        turn_id = turn_id or new_id("turn")
        with self.transaction():
            self._conn.execute(
                "INSERT INTO turns (id, thread_id, user_message_id, "
                "assistant_message_id, state, budget_json, client_turn_id, retry_of, "
                "created_at) VALUES (?, ?, ?, ?, 'queued', ?, ?, ?, ?)",
                (
                    turn_id,
                    thread_id,
                    user_message_id,
                    assistant_message_id,
                    _dump(dict(budget)),
                    client_turn_id,
                    retry_of,
                    self._now_iso(),
                ),
            )
        return self.get_turn(turn_id)  # type: ignore[return-value]

    def get_turn(self, turn_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM turns WHERE id = ?", (turn_id,)
            ).fetchone()
        return self._turn_record(row) if row is not None else None

    def _turn_record(self, row: sqlite3.Row) -> dict[str, Any]:
        return {
            "id": row["id"],
            "thread_id": row["thread_id"],
            "user_message_id": row["user_message_id"],
            "assistant_message_id": row["assistant_message_id"],
            "state": row["state"],
            "reason": row["reason"],
            "started_at": row["started_at"],
            "finished_at": row["finished_at"],
            "budget": _load(row["budget_json"], {}),
            "usage": _load(row["usage_json"], {}),
            "client_turn_id": row["client_turn_id"],
            "retry_of": row["retry_of"],
            "created_at": row["created_at"],
        }

    def find_turn_by_client_id(
        self,
        thread_id: str,
        client_turn_id: str,
        *,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM turns WHERE thread_id = ? AND client_turn_id = ? "
                "AND EXISTS (SELECT 1 FROM threads t WHERE t.id = turns.thread_id "
                "AND t.tenant_id = ?)",
                (thread_id, client_turn_id, tenant_id),
            ).fetchone()
        return self._turn_record(row) if row is not None else None

    def latest_turn(self, thread_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM turns WHERE thread_id = ? "
                "ORDER BY created_at DESC, rowid DESC LIMIT 1",
                (thread_id,),
            ).fetchone()
        return self._turn_record(row) if row is not None else None

    def update_turn(
        self,
        turn_id: str,
        *,
        state: str | None = None,
        reason: str | None = None,
        started_at: str | None = None,
        finished_at: str | None = None,
        usage: Mapping[str, Any] | None = None,
    ) -> None:
        fields: list[str] = []
        values: list[Any] = []
        for column, value in (
            ("state", state),
            ("reason", reason),
            ("started_at", started_at),
            ("finished_at", finished_at),
        ):
            if value is not None:
                fields.append(f"{column} = ?")
                values.append(value)
        if usage is not None:
            fields.append("usage_json = ?")
            values.append(_dump(dict(usage)))
        if not fields:
            return
        values.append(turn_id)
        with self.transaction():
            self._conn.execute(
                f"UPDATE turns SET {', '.join(fields)} WHERE id = ?", values
            )

    def running_turns(self) -> list[dict[str, Any]]:
        """Live turns across every tenant, each carrying its owner.

        Recovery is a boot-wide pass (P2-3 debt): it must settle every orphaned
        turn, not only the owner's, so the tenant is read from the parent thread
        rather than assumed from the store's constructor.
        """

        with self._lock:
            rows = self._conn.execute(
                "SELECT turns.*, threads.tenant_id AS owner_tenant_id FROM turns "
                "LEFT JOIN threads ON threads.id = turns.thread_id "
                "WHERE turns.state IN ('queued', 'running', 'stopping') "
                "ORDER BY turns.created_at"
            ).fetchall()
        records: list[dict[str, Any]] = []
        for row in rows:
            record = self._turn_record(row)
            record["tenant_id"] = row["owner_tenant_id"] or OWNER_TENANT_ID
            records.append(record)
        return records

    # -- runs (P3-1) -------------------------------------------------------

    def _run_value(self, column: str, value: Any) -> Any:
        if column in _RUN_INT_COLUMNS:
            if isinstance(value, bool) or not isinstance(value, int) or value < 0:
                return 0
            return int(value)
        if column == "cost_usd":
            if isinstance(value, bool) or not isinstance(value, (int, float)):
                return 0.0
            return max(0.0, float(value))
        if column in {"thread_id", "turn_id", "started_at", "finished_at",
                      "error_code", "retry_of", "idempotency_key"}:
            if value is None:
                return None
            return str(value)
        return "" if value is None else str(value)

    def _run_record(self, row: sqlite3.Row) -> dict[str, Any]:
        return {column: row[column] for column in _RUN_COLUMNS}

    def create_run(self, record: Mapping[str, Any]) -> dict[str, Any]:
        """Insert one metadata-only run row; a duplicate id is idempotent.

        Conversation content is not storable here by construction: only
        :data:`_RUN_COLUMNS` are read from ``record``. A caller that names a
        forbidden content key is refused instead of being silently stripped, so
        a future writer cannot believe it persisted a prompt.
        """

        extra = set(record) - set(_RUN_COLUMNS)
        forbidden = extra & _RUN_FORBIDDEN_KEYS
        if forbidden:
            raise ValueError(
                "run records hold metadata only; refusing content field(s): "
                + ", ".join(sorted(forbidden))
            )
        now = self._now_iso()
        data = {
            column: self._run_value(column, record.get(column))
            for column in _RUN_COLUMNS
        }
        tenant = validate_tenant_id(str(data.get("tenant_id") or OWNER_TENANT_ID))
        data["tenant_id"] = tenant
        data["run_id"] = str(data.get("run_id") or new_id("run"))
        status = getattr(record.get("status"), "value", record.get("status"))
        status = str(status or "queued")
        if status not in RUN_STATUSES:
            raise ValueError(f"unknown run status {status!r}")
        data["status"] = status
        data["surface"] = str(record.get("surface") or "web")
        data["task_type"] = str(record.get("task_type") or "chat")
        data["created_at"] = str(record.get("created_at") or now)
        data["updated_at"] = str(record.get("updated_at") or data["created_at"])

        columns = ", ".join(_RUN_COLUMNS)
        placeholders = ", ".join("?" for _ in _RUN_COLUMNS)
        values = tuple(data[column] for column in _RUN_COLUMNS)
        with self.transaction():
            self._conn.execute(
                f"INSERT INTO runs ({columns}) VALUES ({placeholders}) "
                "ON CONFLICT(run_id) DO NOTHING",
                values,
            )
            row = self._conn.execute(
                "SELECT * FROM runs WHERE run_id = ? AND tenant_id = ?",
                (data["run_id"], tenant),
            ).fetchone()
        if row is None:
            raise ValueError(
                f"run {data['run_id']} already exists for another tenant"
            )
        return self._run_record(row)

    def get_run(
        self, run_id: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM runs WHERE run_id = ? AND tenant_id = ?",
                (run_id, tenant_id),
            ).fetchone()
        return self._run_record(row) if row is not None else None

    def get_run_by_turn(
        self, turn_id: str, *, tenant_id: str | None = None
    ) -> dict[str, Any] | None:
        """The single run for a chat turn, optionally scoped to one tenant."""

        with self._lock:
            if tenant_id is None:
                row = self._conn.execute(
                    "SELECT * FROM runs WHERE turn_id = ? "
                    "ORDER BY created_at, run_id LIMIT 1",
                    (turn_id,),
                ).fetchone()
            else:
                row = self._conn.execute(
                    "SELECT * FROM runs WHERE turn_id = ? AND tenant_id = ? "
                    "ORDER BY created_at, run_id LIMIT 1",
                    (turn_id, tenant_id),
                ).fetchone()
        return self._run_record(row) if row is not None else None

    def find_run_by_idempotency(
        self,
        idempotency_key: str,
        *,
        tenant_id: str = OWNER_TENANT_ID,
        thread_id: str | None = None,
    ) -> dict[str, Any] | None:
        """The run a replayed key already owns, scoped like the submission."""

        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM runs WHERE tenant_id = ? AND idempotency_key = ? "
                "AND ((thread_id IS NULL AND ? IS NULL) OR thread_id = ?) "
                "ORDER BY created_at, run_id LIMIT 1",
                (tenant_id, idempotency_key, thread_id, thread_id),
            ).fetchone()
        return self._run_record(row) if row is not None else None

    def update_run(
        self,
        run_id: str,
        *,
        tenant_id: str = OWNER_TENANT_ID,
        status: str | None = None,
        updated_at: str | None = None,
        **fields: Any,
    ) -> dict[str, Any] | None:
        """Write one transition unless the row is already terminal.

        The terminal guard is part of the SQL predicate, so two concurrent
        writers cannot both produce a terminal record: the loser's UPDATE
        matches no row and returns ``None``.
        """

        changes: list[str] = ["updated_at = ?"]
        values: list[Any] = [updated_at or self._now_iso()]
        supplied = {column: fields[column] for column in _RUN_UPDATE_COLUMNS
                    if column in fields}
        if status is not None:
            status = getattr(status, "value", status)
            if status not in RUN_STATUSES:
                raise ValueError(f"unknown run status {status!r}")
            supplied["status"] = status
        for column, value in supplied.items():
            if column == "updated_at":
                continue
            changes.append(f"{column} = ?")
            values.append(self._run_value(column, value))
        terminal = tuple(sorted(RUN_TERMINAL_STATUSES))
        placeholders = ", ".join("?" for _ in terminal)
        values.extend([run_id, tenant_id, *terminal])
        with self.transaction():
            cursor = self._conn.execute(
                f"UPDATE runs SET {', '.join(changes)} "
                f"WHERE run_id = ? AND tenant_id = ? "
                f"AND status NOT IN ({placeholders})",
                values,
            )
            if cursor.rowcount == 0:
                return None
            row = self._conn.execute(
                "SELECT * FROM runs WHERE run_id = ? AND tenant_id = ?",
                (run_id, tenant_id),
            ).fetchone()
        return self._run_record(row) if row is not None else None

    def list_runs(
        self,
        *,
        tenant_id: str = OWNER_TENANT_ID,
        thread_id: str | None = None,
        status: str | None = None,
        limit: int = 100,
    ) -> list[dict[str, Any]]:
        clauses = ["tenant_id = ?"]
        params: list[Any] = [tenant_id]
        if thread_id is not None:
            clauses.append("thread_id = ?")
            params.append(thread_id)
        if status is not None:
            clauses.append("status = ?")
            params.append(status)
        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM runs WHERE " + " AND ".join(clauses) +
                " ORDER BY created_at DESC, run_id DESC LIMIT ?",
                (*params, max(1, min(int(limit), 500))),
            ).fetchall()
        return [self._run_record(row) for row in rows]

    def running_runs(
        self, *, tenant_id: str | None = None
    ) -> list[dict[str, Any]]:
        """Runs still in a non-terminal state, optionally one tenant's."""

        non_terminal = tuple(
            status for status in RUN_STATUSES if status not in RUN_TERMINAL_STATUSES
        )
        placeholders = ", ".join("?" for _ in non_terminal)
        clauses = [f"status IN ({placeholders})"]
        params: list[Any] = list(non_terminal)
        if tenant_id is not None:
            clauses.append("tenant_id = ?")
            params.append(tenant_id)
        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM runs WHERE " + " AND ".join(clauses) +
                " ORDER BY created_at, run_id",
                params,
            ).fetchall()
        return [self._run_record(row) for row in rows]

    # -- events ------------------------------------------------------------

    def append_event(
        self,
        thread_id: str,
        event_type: str,
        payload: Mapping[str, Any] | None = None,
        *,
        ts: str | None = None,
    ) -> dict[str, Any]:
        body = dict(payload or {})
        with self.transaction():
            row = self._conn.execute(
                "SELECT COALESCE(MAX(seq), 0) + 1 AS next FROM events WHERE thread_id = ?",
                (thread_id,),
            ).fetchone()
            seq = int(row["next"])
            stamp = ts or self._now_iso()
            self._conn.execute(
                "INSERT INTO events (thread_id, seq, type, payload_json, ts) "
                "VALUES (?, ?, ?, ?, ?)",
                (thread_id, seq, event_type, _dump(body), stamp),
            )
        # Row values are authoritative: a payload key named like a reserved
        # column must not be able to rewrite the envelope.
        return {
            **body,
            "seq": seq,
            "thread_id": thread_id,
            "type": event_type,
            "ts": stamp,
        }

    def events_after(
        self, thread_id: str, after: int = 0, *, limit: int = 500
    ) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM events WHERE thread_id = ? AND seq > ? "
                "ORDER BY seq LIMIT ?",
                (thread_id, int(after), max(1, int(limit))),
            ).fetchall()
        events: list[dict[str, Any]] = []
        for row in rows:
            event = dict(_load(row["payload_json"], {}))
            # Row values are authoritative over any same-named payload key.
            event.update(
                {
                    "seq": row["seq"],
                    "thread_id": row["thread_id"],
                    "type": row["type"],
                    "ts": row["ts"],
                }
            )
            events.append(event)
        return events

    def last_seq(self, thread_id: str) -> int:
        with self._lock:
            row = self._conn.execute(
                "SELECT COALESCE(MAX(seq), 0) AS last FROM events WHERE thread_id = ?",
                (thread_id,),
            ).fetchone()
        return int(row["last"])

    # -- approvals ---------------------------------------------------------

    def _approval_tenant_clause(
        self, tenant_id: str
    ) -> tuple[str, tuple[Any, ...]]:
        """SQL predicate for an approval owned by ``tenant_id``.

        Approvals carry no tenant column of their own (P2-1 adds it to the
        thread, artifact, share, and session tables). Ownership is therefore the
        parent thread's tenant; an approval with no thread id belongs to the
        owner, which is the only admitted tenant.
        """

        return (
            "(EXISTS (SELECT 1 FROM threads t WHERE t.id = approvals.thread_id "
            "AND t.tenant_id = ?) OR (approvals.thread_id = '' AND ? = ?))",
            (tenant_id, tenant_id, OWNER_TENANT_ID),
        )

    def save_approval(
        self, card: Mapping[str, Any], *, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any]:
        """Insert a card once; a later write never moves its state columns.

        The payload is refreshed so a caller that re-saves the same card gets
        its own shape back, but ``status``/``decided_at``/``consumed_at`` belong
        to :meth:`transition_approval`. Otherwise a stale writer could undo a
        decision or a consumption.

        A card whose thread belongs to another tenant is refused, so a scoped
        caller cannot create an approval inside a foreign thread.
        """

        card = dict(card)
        parent = str(card.get("thread_id") or "")
        if parent:
            with self._lock:
                row = self._conn.execute(
                    "SELECT tenant_id FROM threads WHERE id = ?", (parent,)
                ).fetchone()
            if row is not None and row["tenant_id"] != tenant_id:
                raise TenantMismatchError()
        with self.transaction():
            self._conn.execute(
                "INSERT INTO approvals (id, thread_id, turn_id, call_id, source, "
                "status, payload_json, requested_at, expires_at, decided_at, "
                "consumed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) "
                "ON CONFLICT(id) DO UPDATE SET payload_json = excluded.payload_json",
                (
                    card["id"],
                    card.get("thread_id") or "",
                    card.get("turn_id"),
                    card.get("call_id"),
                    card.get("source") or "skill",
                    card.get("status") or "pending",
                    _dump(card),
                    card.get("requested_at") or self._now_iso(),
                    card.get("expires_at") or self._now_iso(),
                    card.get("decided_at"),
                    card.get("consumed_at"),
                ),
            )
        return self.get_approval(card["id"], tenant_id=tenant_id)  # type: ignore[return-value]

    def transition_approval(
        self,
        approval_id: str,
        status: str,
        *,
        allowed_from: Sequence[str] = ("pending",),
        decided_at: str | None = None,
        consumed_at: str | None = None,
        tenant_id: str = OWNER_TENANT_ID,
        skill_execution: SkillApprovalExecution | None = None,
    ) -> dict[str, Any] | None:
        """Guarded, atomic status change. ``None`` means no change was applied.

        The guard is the SQL predicate itself (``WHERE status IN (...)``) and
        the winner is ``rowcount``, so two concurrent decisions — or a decision
        racing a settle — cannot both move the row. The tenant predicate is part
        of the same statement, so a foreign caller cannot move a row even if it
        knows the id.

        An execution consume additionally binds to the skill call and checks
        the stored expiry under the same write transaction. An elapsed expiry
        changes the result to ``expired``; invalid authority leaves the row alone.
        """

        allowed = tuple(dict.fromkeys(str(item) for item in allowed_from))
        if not allowed:  # pragma: no cover - callers always name a source state
            raise ValueError("allowed_from must name at least one status")
        placeholders = ", ".join("?" for _ in allowed)
        tenant_clause, tenant_params = self._approval_tenant_clause(tenant_id)
        predicate = f"id = ? AND status IN ({placeholders}) AND {tenant_clause}"
        params = (approval_id, *allowed, *tenant_params)
        if skill_execution is not None:
            if status != "consumed" or allowed != ("approved",) or (
                decided_at is not None or consumed_at is not None
            ):
                raise ValueError("skill execution must consume an approved row using its clock")
            predicate += " AND source = 'skill' AND turn_id = ?"
            params += (skill_execution.turn_id,)
        with self.transaction(require_outermost=skill_execution is not None):
            if skill_execution is not None:
                row = self._conn.execute(
                    f"SELECT expires_at, payload_json FROM approvals WHERE {predicate}", params
                ).fetchone()
                if row is None:
                    return None
                card = _load(row["payload_json"], {})
                if (
                    not isinstance(card, dict)
                    or card.get("turn_id") != skill_execution.turn_id
                    or card.get("tool") != skill_execution.tool
                    or card.get("arguments_digest") != skill_execution.arguments_digest
                ):
                    return None
                try:
                    expiry = datetime.fromisoformat(row["expires_at"])
                    if expiry.tzinfo is None:
                        expiry = expiry.replace(tzinfo=timezone.utc)
                    expiry = expiry.astimezone(timezone.utc)
                except (TypeError, ValueError, OverflowError):
                    return None
                # Sample only after BEGIN IMMEDIATE and validation. A projection
                # or SQLite writer can hold this consume past the deadline.
                now = skill_execution.now()
                if now.tzinfo is None:
                    now = now.replace(tzinfo=timezone.utc)
                if now >= expiry:
                    status, decided_at = "expired", iso_now(now)
                else:
                    consumed_at = iso_now(now)

            fields = ["status = ?"]
            values: list[Any] = [status]
            if decided_at is not None:
                fields.append("decided_at = ?")
                values.append(decided_at)
            if consumed_at is not None:
                fields.append("consumed_at = ?")
                values.append(consumed_at)
            cursor = self._conn.execute(
                f"UPDATE approvals SET {', '.join(fields)} WHERE {predicate}",
                (*values, *params),
            )
            if cursor.rowcount == 0:
                return None
            row = self._conn.execute(
                f"SELECT * FROM approvals WHERE id = ? AND {tenant_clause}",
                (approval_id, *tenant_params),
            ).fetchone()
        return self._approval_record(row) if row is not None else None

    def get_approval(
        self, approval_id: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any] | None:
        tenant_clause, tenant_params = self._approval_tenant_clause(tenant_id)
        with self._lock:
            row = self._conn.execute(
                f"SELECT * FROM approvals WHERE id = ? AND {tenant_clause}",
                (approval_id, *tenant_params),
            ).fetchone()
        return self._approval_record(row) if row is not None else None

    def _approval_record(self, row: sqlite3.Row) -> dict[str, Any]:
        card = _load(row["payload_json"], {})
        card["status"] = row["status"]
        card["decided_at"] = row["decided_at"]
        card["consumed_at"] = row["consumed_at"]
        return card

    def list_approvals(
        self,
        *,
        status: str | None = None,
        thread_id: str | None = None,
        limit: int = 50,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> list[dict[str, Any]]:
        clauses: list[str] = []
        params: list[Any] = []
        if status:
            clauses.append("status = ?")
            params.append(status)
        if thread_id:
            clauses.append("thread_id = ?")
            params.append(thread_id)
        tenant_clause, tenant_params = self._approval_tenant_clause(tenant_id)
        clauses.append(tenant_clause)
        params.extend(tenant_params)
        where = " WHERE " + " AND ".join(clauses)
        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM approvals" + where +
                " ORDER BY requested_at DESC LIMIT ?",
                (*params, max(1, min(int(limit), 200))),
            ).fetchall()
        return [self._approval_record(row) for row in rows]

    def set_approval_status(
        self,
        approval_id: str,
        status: str,
        *,
        decided_at: str | None = None,
        consumed_at: str | None = None,
        allowed_from: Sequence[str] | None = None,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> dict[str, Any] | None:
        """Move an approval along its lifecycle; never reopens a settled one."""

        if self.get_approval(approval_id, tenant_id=tenant_id) is None:
            return None
        allowed = (
            allowed_from
            if allowed_from is not None
            else APPROVAL_TRANSITIONS.get(status, ())
        )
        updated = self.transition_approval(
            approval_id,
            status,
            allowed_from=allowed,
            decided_at=decided_at,
            consumed_at=consumed_at,
            tenant_id=tenant_id,
        )
        return (
            updated
            if updated is not None
            else self.get_approval(approval_id, tenant_id=tenant_id)
        )

    # -- artifacts ---------------------------------------------------------

    def create_artifact(
        self, meta: Mapping[str, Any], *, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any]:
        card = dict(meta)
        tenant = validate_tenant_id(str(card.get("tenant_id") or tenant_id))
        thread_id = card.get("thread_id")
        if thread_id:
            with self._lock:
                parent = self._conn.execute(
                    "SELECT tenant_id FROM threads WHERE id = ?", (thread_id,)
                ).fetchone()
            if parent is not None and parent["tenant_id"] != tenant:
                raise TenantMismatchError()
        with self.transaction():
            self._conn.execute(
                "INSERT INTO artifacts (handle, tenant_id, thread_id, name, kind, "
                "mime, size_bytes, sha256, storage_path, created_at, pages, rows) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    card["handle"],
                    tenant,
                    thread_id,
                    card["name"],
                    card["kind"],
                    card["mime"],
                    int(card["size_bytes"]),
                    card["sha256"],
                    card["storage_path"],
                    card.get("created_at") or self._now_iso(),
                    card.get("pages"),
                    card.get("rows"),
                ),
            )
        return self.get_artifact(card["handle"], tenant_id=tenant)  # type: ignore[return-value]

    def get_artifact(
        self, handle: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM artifacts WHERE handle = ? AND tenant_id = ? "
                "AND deleted_at IS NULL",
                (handle, tenant_id),
            ).fetchone()
        return self._artifact_record(row) if row is not None else None

    def _artifact_record(self, row: sqlite3.Row) -> dict[str, Any]:
        return {
            "handle": row["handle"],
            "tenant_id": row["tenant_id"],
            "thread_id": row["thread_id"],
            "name": row["name"],
            "kind": row["kind"],
            "mime": row["mime"],
            "size_bytes": row["size_bytes"],
            "sha256": row["sha256"],
            "storage_path": row["storage_path"],
            "created_at": row["created_at"],
            "pages": row["pages"],
            "rows": row["rows"],
        }

    def bind_artifact(
        self,
        handle: str,
        thread_id: str,
        *,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> bool:
        """Claim an unbound upload for one thread. Never re-points a bound one.

        Both sides of the claim are checked against the tenant in the same
        statement, so a caller cannot attach a foreign artifact to its own
        thread or claim an upload into a foreign thread.
        """

        with self.transaction():
            cursor = self._conn.execute(
                "UPDATE artifacts SET thread_id = ? "
                "WHERE handle = ? AND tenant_id = ? AND thread_id IS NULL "
                "AND deleted_at IS NULL "
                "AND EXISTS (SELECT 1 FROM threads t WHERE t.id = ? "
                "AND t.tenant_id = ?)",
                (thread_id, handle, tenant_id, thread_id, tenant_id),
            )
            return cursor.rowcount > 0

    def delete_artifacts_for_thread(
        self, thread_id: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> None:
        with self.transaction():
            self._conn.execute(
                "UPDATE artifacts SET deleted_at = ? "
                "WHERE thread_id = ? AND tenant_id = ?",
                (self._now_iso(), thread_id, tenant_id),
            )

    # -- owner sessions (KEL-24 M4-C) --------------------------------------

    def session_insert(
        self,
        id_hash: str,
        label: str,
        created_at: float,
        last_seen: float,
        expires_at: float,
        *,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> None:
        """Persist one session row. The primary key is the hashed id only."""

        tenant = validate_tenant_id(tenant_id)
        with self.transaction():
            self._conn.execute(
                "INSERT INTO sessions "
                "(id_hash, tenant_id, label, created_at, last_seen, expires_at, "
                "revoked_at) VALUES (?, ?, ?, ?, ?, ?, NULL) "
                "ON CONFLICT(id_hash) DO UPDATE SET "
                "tenant_id = excluded.tenant_id, label = excluded.label, "
                "created_at = excluded.created_at, "
                "last_seen = excluded.last_seen, expires_at = excluded.expires_at, "
                "revoked_at = NULL",
                (id_hash, tenant, label, created_at, last_seen, expires_at),
            )
        self._record_audit(
            "session_minted",
            actor="owner",
            outcome="created",
            tenant_id=tenant,
            extra={"credential": "session", "id_short": id_hash[:8]},
        )

    def session_get(
        self, id_hash: str, *, now: float, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any] | None:
        """Return a live, unrevoked session row, or ``None``."""

        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM sessions WHERE id_hash = ? AND tenant_id = ? "
                "AND revoked_at IS NULL AND expires_at > ?",
                (id_hash, tenant_id, now),
            ).fetchone()
        return dict(row) if row is not None else None

    def session_touch(
        self,
        id_hash: str,
        *,
        last_seen: float,
        expires_at: float,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> bool:
        """Roll one live session forward; ``False`` if it is gone or expired."""

        with self.transaction():
            cursor = self._conn.execute(
                "UPDATE sessions SET last_seen = ?, expires_at = ? "
                "WHERE id_hash = ? AND tenant_id = ? AND revoked_at IS NULL "
                "AND expires_at > ?",
                (last_seen, expires_at, id_hash, tenant_id, last_seen),
            )
            return cursor.rowcount > 0

    def session_revoke(
        self, id_hash: str, *, revoked_at: float, tenant_id: str = OWNER_TENANT_ID
    ) -> bool:
        """Mark one session revoked. Revoking twice is idempotent."""

        with self.transaction():
            cursor = self._conn.execute(
                "UPDATE sessions SET revoked_at = ? "
                "WHERE id_hash = ? AND tenant_id = ? AND revoked_at IS NULL",
                (revoked_at, id_hash, tenant_id),
            )
            revoked = cursor.rowcount > 0
        if revoked:
            self._record_audit(
                "session_revoked",
                actor="owner",
                outcome="revoked",
                tenant_id=tenant_id,
                extra={"credential": "session", "id_short": id_hash[:8]},
            )
        return revoked

    def session_revoke_all(
        self, *, revoked_at: float, tenant_id: str = OWNER_TENANT_ID
    ) -> int:
        with self.transaction():
            count = self._conn.execute(
                "UPDATE sessions SET revoked_at = ? "
                "WHERE tenant_id = ? AND revoked_at IS NULL",
                (revoked_at, tenant_id),
            ).rowcount
        if count > 0:
            self._record_audit(
                "sessions_revoked",
                actor="owner",
                outcome="revoked",
                tenant_id=tenant_id,
                extra={"credential": "session", "count": count},
            )
        return count

    def session_list(
        self, *, now: float, tenant_id: str = OWNER_TENANT_ID
    ) -> list[dict[str, Any]]:
        """Live sessions, most recently seen first. No label is ever logged."""

        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM sessions WHERE tenant_id = ? "
                "AND revoked_at IS NULL AND expires_at > ? "
                "ORDER BY last_seen DESC, id_hash ASC",
                (tenant_id, now),
            ).fetchall()
        return [dict(row) for row in rows]

    def session_find_prefix(
        self, prefix: str, *, now: float, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any] | None:
        """Resolve a short id prefix only when exactly one live row matches."""

        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM sessions WHERE tenant_id = ? "
                "AND revoked_at IS NULL AND expires_at > ? "
                "AND substr(id_hash, 1, ?) = ? LIMIT 2",
                (tenant_id, now, len(prefix), prefix),
            ).fetchall()
        return dict(rows[0]) if len(rows) == 1 else None

    def session_count(
        self, *, now: float, tenant_id: str = OWNER_TENANT_ID
    ) -> int:
        with self._lock:
            row = self._conn.execute(
                "SELECT COUNT(*) AS n FROM sessions "
                "WHERE tenant_id = ? AND revoked_at IS NULL AND expires_at > ?",
                (tenant_id, now),
            ).fetchone()
        return int(row["n"])

    def session_enforce_max(
        self, max_entries: int, *, now: float, tenant_id: str = OWNER_TENANT_ID
    ) -> int:
        """Delete the oldest live sessions until at most ``max_entries`` remain."""

        removed = 0
        with self.transaction():
            while True:
                row = self._conn.execute(
                    "SELECT id_hash FROM sessions "
                    "WHERE tenant_id = ? AND revoked_at IS NULL AND expires_at > ? "
                    "ORDER BY last_seen ASC, id_hash ASC LIMIT 1",
                    (tenant_id, now),
                ).fetchone()
                live = self._conn.execute(
                    "SELECT COUNT(*) AS n FROM sessions "
                    "WHERE tenant_id = ? AND revoked_at IS NULL AND expires_at > ?",
                    (tenant_id, now),
                ).fetchone()["n"]
                if row is None or live <= max_entries:
                    return removed
                self._conn.execute(
                    "DELETE FROM sessions WHERE id_hash = ? AND tenant_id = ?",
                    (row["id_hash"], tenant_id),
                )
                removed += 1

    def session_prune(self, *, now: float, revoked_before: float) -> int:
        """Delete expired rows and revoked rows past their audit grace.

        A revoked row is kept only until ``expires_at`` (already bounded by the
        session TTL), so the table cannot grow without limit even when
        devices are revoked rather than evicted.
        """

        with self.transaction():
            return self._conn.execute(
                "DELETE FROM sessions "
                "WHERE expires_at <= ? OR (revoked_at IS NOT NULL AND revoked_at <= ?)",
                (now, revoked_before),
            ).rowcount

    # -- share links (KEL-28 M4-F) -----------------------------------------

    def share_create(
        self,
        *,
        token_hash: str,
        thread_id: str,
        snapshot: Mapping[str, Any],
        ttl_seconds: float,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> dict[str, Any]:
        """Insert one frozen snapshot. The raw token never reaches this layer.

        The store clock stamps ``created_at``/``expires_at`` into the snapshot
        as well as the row, so the response and every later read agree on one
        clock. A new share is always a new row and a new token; there is no
        update-in-place path (ADR 0002 §16).

        The insert re-checks the parent inside this write transaction with
        ``WHERE EXISTS``: a purge that committed between the caller's read and
        this statement (another process on the same file) inserts no row and
        raises :class:`ThreadGoneError`, so an orphan share can never exist.
        """

        tenant = validate_tenant_id(tenant_id)
        now = self._now()
        created_at = iso_now(now)
        expires_at = iso_now(now + timedelta(seconds=max(0.0, float(ttl_seconds))))
        frozen = dict(snapshot)
        frozen["created_at"] = created_at
        frozen["expires_at"] = expires_at
        payload = _dump(frozen)
        with self.transaction():
            cursor = self._conn.execute(
                "INSERT INTO shares (token_hash, owner_id, tenant_id, thread_id, "
                "snapshot_json, snapshot_bytes, created_at, expires_at, "
                "revoked_at) SELECT ?, ?, ?, ?, ?, ?, ?, ?, NULL "
                "WHERE EXISTS (SELECT 1 FROM threads t WHERE t.id = ? "
                "AND t.tenant_id = ? AND t.deleted_at IS NULL)",
                (
                    token_hash,
                    OWNER_TENANT_ID,
                    tenant,
                    thread_id,
                    payload,
                    len(payload.encode("utf-8")),
                    created_at,
                    expires_at,
                    thread_id,
                    tenant,
                ),
            )
            if cursor.rowcount == 0:
                raise ThreadGoneError(thread_id)
        return self.share_get_any(token_hash, tenant_id=tenant)  # type: ignore[return-value]

    def _share_record(self, row: sqlite3.Row) -> dict[str, Any]:
        return {
            "token_hash": row["token_hash"],
            "owner_id": row["owner_id"],
            "tenant_id": row["tenant_id"],
            "thread_id": row["thread_id"],
            "snapshot": _load(row["snapshot_json"], {}),
            "snapshot_bytes": int(row["snapshot_bytes"]),
            "created_at": row["created_at"],
            "expires_at": row["expires_at"],
            "revoked_at": row["revoked_at"],
        }

    def share_get(
        self,
        token_hash: str,
        *,
        now: str | None = None,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> dict[str, Any] | None:
        """Resolve a live link by its hash. Unknown, expired, revoked, purged
        and soft-deleted-parent rows are all ``None``.

        The lookup joins the parent thread so a public read agrees with
        :meth:`share_alive`. ``share_get_any`` and the owner listing
        deliberately do not apply this predicate, so an owner can still see a
        soft-deleted parent's row until the sweep deletes it. The tenant is
        part of the key so one deployment cannot resolve another tenant's
        link; a public route passes the tenant the token belongs to. Every
        failure is indistinguishable by construction.
        """

        moment = now or self._now_iso()
        with self._lock:
            row = self._conn.execute(
                f"SELECT s.* {_SHARE_LIVE_SQL}",
                (token_hash, tenant_id, moment),
            ).fetchone()
        return self._share_record(row) if row is not None else None

    def share_alive(
        self,
        token_hash: str,
        *,
        now: str | None = None,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> bool:
        """Boolean liveness over the same predicate as :meth:`share_get`.

        This is the stream's per-handoff check. It selects ``1`` only, so a
        replay never reads or JSON-decodes ``snapshot_json``; the caller is
        still responsible for converting any store failure to ``False``.
        """

        moment = now or self._now_iso()
        with self._lock:
            row = self._conn.execute(
                f"SELECT 1 {_SHARE_LIVE_SQL} LIMIT 1",
                (token_hash, tenant_id, moment),
            ).fetchone()
        return row is not None

    def share_get_any(
        self, token_hash: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> dict[str, Any] | None:
        """Return a row whatever its state, for the owner's own listing."""

        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM shares WHERE token_hash = ? AND tenant_id = ?",
                (token_hash, tenant_id),
            ).fetchone()
        return self._share_record(row) if row is not None else None

    def share_list(
        self, thread_id: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> list[dict[str, Any]]:
        """All rows for one thread, newest first. Includes revoked and expired."""

        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM shares WHERE thread_id = ? AND tenant_id = ? "
                "ORDER BY created_at DESC, token_hash ASC",
                (thread_id, tenant_id),
            ).fetchall()
        return [self._share_record(row) for row in rows]

    def share_revoke(
        self, token_hash: str, *, revoked_at: str | None = None,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> bool:
        """Set ``revoked_at`` once. The row is kept for the sweep, not deleted."""

        stamp = revoked_at or self._now_iso()
        with self.transaction():
            cursor = self._conn.execute(
                "UPDATE shares SET revoked_at = ? "
                "WHERE token_hash = ? AND tenant_id = ? AND revoked_at IS NULL",
                (stamp, token_hash, tenant_id),
            )
            return cursor.rowcount > 0

    def share_revoke_thread(
        self, thread_id: str, *, tenant_id: str = OWNER_TENANT_ID
    ) -> list[str]:
        """Revoke every live link for one thread in one transaction."""

        stamp = self._now_iso()
        with self.transaction():
            rows = self._conn.execute(
                "SELECT token_hash FROM shares WHERE thread_id = ? "
                "AND tenant_id = ? AND revoked_at IS NULL",
                (thread_id, tenant_id),
            ).fetchall()
            hashes = [str(row["token_hash"]) for row in rows]
            if hashes:
                self._conn.execute(
                    "UPDATE shares SET revoked_at = ? WHERE thread_id = ? "
                    "AND tenant_id = ? AND revoked_at IS NULL",
                    (stamp, thread_id, tenant_id),
                )
        return hashes

    def share_revoke_prefix(
        self, thread_id: str, prefix: str, *, revoked_at: str | None = None,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> dict[str, Any] | None:
        """Revoke one link by its public id, only when the shape is exact.

        The listing's ``id`` is the first :data:`SHARE_ID_LENGTH` hex characters
        of the token hash. Anything else — empty, a shorter prefix, uppercase,
        a full token — is not a public id and is refused without a query, so
        the short id is the only thing this route ever accepts.
        """

        if not _SHARE_ID_RE.fullmatch(prefix or ""):
            return None
        stamp = revoked_at or self._now_iso()
        with self.transaction():
            rows = self._conn.execute(
                "SELECT * FROM shares WHERE thread_id = ? AND tenant_id = ? "
                "AND revoked_at IS NULL AND substr(token_hash, 1, ?) = ? "
                "LIMIT 2",
                (thread_id, tenant_id, SHARE_ID_LENGTH, prefix),
            ).fetchall()
            if len(rows) != 1:
                return None
            record = self._share_record(rows[0])
            self._conn.execute(
                "UPDATE shares SET revoked_at = ? "
                "WHERE token_hash = ? AND tenant_id = ?",
                (stamp, record["token_hash"], tenant_id),
            )
            record["revoked_at"] = stamp
        return record

    def share_record_view(
        self, token_hash: str, *, day: str | None = None
    ) -> int:
        """Increment the aggregate counter and return that day's total.

        One row per ``(day, token_hash)``. No viewer identity, address, or
        agent is stored; a first view of the day is also the only audit event
        the API writes for that day.
        """

        bucket = day or self._now_iso()[:10]
        with self.transaction():
            self._conn.execute(
                "INSERT INTO share_views (day, token_hash, views) VALUES (?, ?, 1) "
                "ON CONFLICT(day, token_hash) DO UPDATE SET views = views + 1",
                (bucket, token_hash),
            )
            row = self._conn.execute(
                "SELECT views FROM share_views WHERE day = ? AND token_hash = ?",
                (bucket, token_hash),
            ).fetchone()
        return int(row["views"]) if row is not None else 0

    def share_views_total(self, token_hash: str) -> int:
        with self._lock:
            row = self._conn.execute(
                "SELECT COALESCE(SUM(views), 0) AS n FROM share_views "
                "WHERE token_hash = ?",
                (token_hash,),
            ).fetchone()
        return int(row["n"])

    def share_sweep(
        self, *, revoked_grace_seconds: float = 0.0
    ) -> dict[str, int]:
        """Delete expired, revoked and orphaned share rows outside a read path.

        Boot/daily maintenance and share creation call this. The share GET
        never does, so a concurrent reader cannot lose its row mid-request.

        "Orphaned" means the parent thread is gone *or soft-deleted*: the read
        path already treats a ``deleted_at`` row as absent, so a link that still
        resolved against it would outlive the thread it copies.
        """

        moment = self._now()
        now = iso_now(moment)
        revoked_before = iso_now(
            moment - timedelta(seconds=max(0.0, float(revoked_grace_seconds)))
        )
        with self.transaction():
            rows = self._conn.execute(
                "SELECT token_hash FROM shares WHERE expires_at <= ? "
                "OR (revoked_at IS NOT NULL AND revoked_at <= ?) "
                "OR NOT EXISTS (SELECT 1 FROM threads t WHERE t.id = shares.thread_id "
                "AND t.tenant_id = shares.tenant_id AND t.deleted_at IS NULL)",
                (now, revoked_before),
            ).fetchall()
            hashes = [str(row["token_hash"]) for row in rows]
            views = 0
            for start in range(0, len(hashes), 500):
                chunk = hashes[start : start + 500]
                placeholders = ", ".join("?" for _ in chunk)
                views += self._conn.execute(
                    f"DELETE FROM share_views WHERE token_hash IN ({placeholders})",
                    chunk,
                ).rowcount
            removed = 0
            if hashes:
                for start in range(0, len(hashes), 500):
                    chunk = hashes[start : start + 500]
                    placeholders = ", ".join("?" for _ in chunk)
                    removed += self._conn.execute(
                        f"DELETE FROM shares WHERE token_hash IN ({placeholders})",
                        chunk,
                    ).rowcount
        return {"shares": removed, "views": views}

    # -- retention ---------------------------------------------------------

    def purge_thread(
        self,
        thread_id: str,
        *,
        on_artifacts: Callable[[Sequence[Mapping[str, Any]]], Any] | None = None,
        vacuum: bool = True,
        tenant_id: str = OWNER_TENANT_ID,
    ) -> dict[str, Any]:
        """Hard-delete one thread and everything that belongs to it.

        Every row is removed in a single transaction: messages, their blocks,
        the wire log, turns, approvals, artifact registry rows, and the thread
        itself. Nothing is left flagged ``deleted_at`` — a second call finds no
        rows and returns zero counts instead of failing.

        The live-turn check runs *inside* that transaction, before any delete:
        a turn in ``queued``, ``running`` or ``stopping`` makes a purge
        impossible to do cleanly (its finalize step would append events and
        update rows that no longer exist), so the transaction aborts with
        :class:`ThreadBusyError` and the caller retries after the turn settles.
        No partial delete can be observed.

        Filesystem work cannot join a SQLite transaction, so the artifact
        metadata is captured before the delete and handed to ``on_artifacts``
        *after* commit. That callback owns unlinking bytes and dropping the
        derived index. A callback failure is reported, not raised: the rows are
        already gone, and the orphan sweep will retry the leftovers.

        ``VACUUM`` runs after commit when this call owns the transaction, so
        the space a thread occupied is actually returned to the filesystem.
        """

        artifact_rows: list[dict[str, Any]] = []
        counts = {
            "messages": 0,
            "blocks": 0,
            "events": 0,
            "turns": 0,
            "approvals": 0,
            "artifacts": 0,
            "shares": 0,
            "share_views": 0,
        }
        deleted_thread = False
        with self.transaction():
            owned = self._conn.execute(
                "SELECT id FROM threads WHERE id = ? AND tenant_id = ?",
                (thread_id, tenant_id),
            ).fetchone()
            if owned is None:
                # Nothing belongs to this caller. The report is empty rather
                # than an error so a purge of a missing thread stays idempotent
                # and cannot reveal whether another tenant owns the id.
                pass
            else:
                live = self._conn.execute(
                    "SELECT id FROM turns WHERE thread_id = ? AND state IN "
                    f"({', '.join('?' for _ in LIVE_TURN_STATES)}) "
                    "ORDER BY created_at, rowid",
                    (thread_id, *LIVE_TURN_STATES),
                ).fetchall()
                if live:
                    raise ThreadBusyError(thread_id, [row["id"] for row in live])
                artifact_rows = [
                    self._artifact_record(row)
                    for row in self._conn.execute(
                        "SELECT * FROM artifacts WHERE thread_id = ? "
                        "AND tenant_id = ?",
                        (thread_id, tenant_id),
                    ).fetchall()
                ]
                counts["blocks"] = self._conn.execute(
                    "DELETE FROM blocks WHERE message_id IN "
                    "(SELECT id FROM messages WHERE thread_id = ?)",
                    (thread_id,),
                ).rowcount
                counts["messages"] = self._conn.execute(
                    "DELETE FROM messages WHERE thread_id = ?", (thread_id,)
                ).rowcount
                counts["events"] = self._conn.execute(
                    "DELETE FROM events WHERE thread_id = ?", (thread_id,)
                ).rowcount
                counts["approvals"] = self._conn.execute(
                    "DELETE FROM approvals WHERE thread_id = ?", (thread_id,)
                ).rowcount
                counts["turns"] = self._conn.execute(
                    "DELETE FROM turns WHERE thread_id = ?", (thread_id,)
                ).rowcount
                counts["artifacts"] = self._conn.execute(
                    "DELETE FROM artifacts WHERE thread_id = ? AND tenant_id = ?",
                    (thread_id, tenant_id),
                ).rowcount
                # A share never survives its thread: the snapshot, every link
                # and the aggregate view counters go in the same transaction
                # (§8).
                share_hashes = [
                    str(row["token_hash"])
                    for row in self._conn.execute(
                        "SELECT token_hash FROM shares WHERE thread_id = ? "
                        "AND tenant_id = ?",
                        (thread_id, tenant_id),
                    ).fetchall()
                ]
                counts["shares"] = self._conn.execute(
                    "DELETE FROM shares WHERE thread_id = ? AND tenant_id = ?",
                    (thread_id, tenant_id),
                ).rowcount
                for start in range(0, len(share_hashes), 500):
                    chunk = share_hashes[start : start + 500]
                    placeholders = ", ".join("?" for _ in chunk)
                    counts["share_views"] += self._conn.execute(
                        f"DELETE FROM share_views WHERE token_hash IN "
                        f"({placeholders})",
                        chunk,
                    ).rowcount
                deleted_thread = (
                    self._conn.execute(
                        "DELETE FROM threads WHERE id = ? AND tenant_id = ?",
                        (thread_id, tenant_id),
                    ).rowcount
                    > 0
                )

        report: dict[str, Any] = {
            "thread_id": thread_id,
            "deleted": deleted_thread,
            **counts,
            "artifact_handles": [row["handle"] for row in artifact_rows],
            "vacuumed": False,
        }
        if on_artifacts is not None and artifact_rows:
            try:
                report["files"] = on_artifacts(artifact_rows)
            except Exception as exc:  # noqa: BLE001 - rows are already gone
                report["files"] = {
                    "error": type(exc).__name__,
                    "retry": "orphan_sweep",
                }
        if vacuum:
            report["vacuumed"] = self.vacuum()
        return report

    def _orphan_filter(
        self,
        alias: str,
        cutoff: str,
        skip_handles: Sequence[str],
    ) -> tuple[str, list[Any]]:
        """SQL predicate for "older than the grace window and parentless".

        ``parentless`` is evaluated by the database at the moment the
        statement runs: a row whose ``thread_id`` is unset, whose parent thread
        no longer exists, or whose parent is soft-deleted. A soft-deleted
        thread is invisible to every read, so its uploads are unreachable the
        same way an interrupted delete's rows are. Both the read and the delete
        go through this one predicate so they cannot drift apart.
        """

        clauses = [
            f"{alias}.created_at < ?",
            f"({alias}.thread_id IS NULL OR NOT EXISTS "
            f"(SELECT 1 FROM threads t WHERE t.id = {alias}.thread_id "
            "AND t.deleted_at IS NULL))",
        ]
        params: list[Any] = [cutoff]
        skipped = tuple(dict.fromkeys(str(handle) for handle in skip_handles))
        if skipped:
            placeholders = ", ".join("?" for _ in skipped)
            clauses.append(f"{alias}.handle NOT IN ({placeholders})")
            params.extend(skipped)
        return " AND ".join(clauses), params

    def orphan_artifact_rows(
        self,
        cutoff: str,
        *,
        skip_handles: Sequence[str] = (),
    ) -> list[dict[str, Any]]:
        """Artifact rows older than ``cutoff`` with no live parent thread.

        A row is orphaned when it was never claimed (``thread_id IS NULL``) or
        when its thread row is gone (an interrupted delete). Callers pass the
        handles still referenced by a live turn in ``skip_handles`` so a sweep
        can never race a turn that is about to claim an upload.

        This is a read-only view for diagnostics; :meth:`delete_orphan_artifacts`
        is the sweep's writer, because only a delete under the same predicate
        is atomic with respect to a concurrent claim.
        """

        where, params = self._orphan_filter("a", cutoff, skip_handles)
        with self._lock:
            rows = self._conn.execute(
                "SELECT a.* FROM artifacts a WHERE " + where, params
            ).fetchall()
        return [self._artifact_record(row) for row in rows]

    def delete_orphan_artifacts(
        self,
        cutoff: str,
        *,
        skip_handles: Sequence[str] = (),
    ) -> list[dict[str, Any]]:
        """Atomically delete parentless artifact rows older than ``cutoff``.

        Selection and deletion share one transaction, and the ``DELETE``
        re-evaluates the parentless predicate itself, so a row claimed by a
        thread between the two statements (another process on the same file)
        survives and is not reported. The returned records are exactly the
        rows that were removed — never "the rows we meant to remove" — which
        keeps caller counts and filesystem cleanup honest.
        """

        where, params = self._orphan_filter("artifacts", cutoff, skip_handles)
        with self.transaction():
            rows = self._conn.execute(
                "SELECT * FROM artifacts WHERE " + where, params
            ).fetchall()
            records = [self._artifact_record(row) for row in rows]
            handles = [record["handle"] for record in records]
            if not handles:
                return []
            gone: set[str] = set()
            # SQLite's bound-variable limit is 999 on older builds.
            for start in range(0, len(handles), 500):
                chunk = handles[start : start + 500]
                placeholders = ", ".join("?" for _ in chunk)
                self._conn.execute(
                    f"DELETE FROM artifacts WHERE handle IN ({placeholders}) "
                    "AND (thread_id IS NULL OR NOT EXISTS "
                    "(SELECT 1 FROM threads t WHERE t.id = artifacts.thread_id "
                    "AND t.deleted_at IS NULL))",
                    chunk,
                )
                survivors = self._conn.execute(
                    f"SELECT handle FROM artifacts WHERE handle IN ({placeholders})",
                    chunk,
                ).fetchall()
                gone.update(
                    handle
                    for handle in chunk
                    if handle not in {row["handle"] for row in survivors}
                )
            deleted = [record for record in records if record["handle"] in gone]
        return deleted

    def delete_artifacts(self, handles: Sequence[str]) -> int:
        """Hard-delete artifact registry rows by handle. Idempotent."""

        unique = tuple(dict.fromkeys(str(handle) for handle in handles))
        if not unique:
            return 0
        deleted = 0
        with self.transaction():
            # SQLite's bound-variable limit is 999 on older builds.
            for start in range(0, len(unique), 500):
                chunk = unique[start : start + 500]
                placeholders = ", ".join("?" for _ in chunk)
                deleted += self._conn.execute(
                    f"DELETE FROM artifacts WHERE handle IN ({placeholders})",
                    chunk,
                ).rowcount
        return deleted

    def artifact_handles(self) -> set[str]:
        with self._lock:
            rows = self._conn.execute("SELECT handle FROM artifacts").fetchall()
        return {row["handle"] for row in rows}

    def artifact_storage_paths(self) -> set[str]:
        with self._lock:
            rows = self._conn.execute(
                "SELECT storage_path FROM artifacts"
            ).fetchall()
        return {row["storage_path"] for row in rows}

    def referenced_artifact_handles(self) -> set[str]:
        """Handles mentioned in any message block, live turn or not.

        Used by the orphan sweep: an upload that is still referenced must not
        be deleted out from under a turn, even when its registry row looks
        unbound.
        """

        with self._lock:
            rows = self._conn.execute("SELECT payload_json FROM blocks").fetchall()
        handles: set[str] = set()
        for row in rows:
            handles.update(_ARTIFACT_HANDLE_RE.findall(row["payload_json"] or ""))
        return handles

    # -- recovery ----------------------------------------------------------

    def snapshot(self, thread_id: str, *, limit: int = 50, before: str | None = None,
                 tenant_id: str = OWNER_TENANT_ID
                 ) -> tuple[dict[str, Any] | None, list[dict[str, Any]], int, bool]:
        # Pin a single WAL read view without taking SQLite's writer lock.
        with self._lock, self._sqlite_transaction("BEGIN"):
            thread = self.get_thread(thread_id, tenant_id=tenant_id)
            if thread is None:
                return None, [], 0, False
            messages, has_more = self.list_messages(thread_id, limit=limit, before=before)
            return thread, messages, self.last_seq(thread_id), has_more


def _encode_cursor(updated_at: str, thread_id: str) -> str:
    raw = json.dumps([updated_at, thread_id], separators=(",", ":")).encode("utf-8")
    return base64.urlsafe_b64encode(raw).decode("ascii")


def _decode_cursor(cursor: str) -> tuple[str, str] | None:
    try:
        raw = base64.urlsafe_b64decode(cursor.encode("ascii"))
        value = json.loads(raw)
    except (ValueError, TypeError, json.JSONDecodeError):
        return None
    if not isinstance(value, list) or len(value) != 2:
        return None
    return str(value[0]), str(value[1])
