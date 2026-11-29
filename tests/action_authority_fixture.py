"""Test-only approval and one-shot claim fixture for the fixed fake reply action.

This is not product authority. It stores synthetic ``fake.reply`` metadata only:
one bounded ``{"text": str}`` payload, typed immutable bindings, fixed
pending/approved/denied/expired/claimed states, and a claim transaction that
rechecks the live grant and record revision before inserting a unique claim.
Nothing here dispatches a tool, command, shell, network request, or real effect.

Harness boundaries: the same injected test actor is intentionally allowed to
request and approve; that is not authentication. ``claim`` and
``record_delivered`` are fixture transitions, not public product APIs.
``get_claim`` is recovery observation only and never dispatch permission, and
there is no generic retry or historical record guarantee. A target revision is
one logical fake action: the claims table uniquely keys
``(tenant, target_id, action_revision)`` independent of approval id, approver,
or refreshed grant, so at most one fake send occurs per target revision. The
SQLite schema is created only in the caller's disposable test database; this
module is not shipped.

A claimed but unsettled record is durably uncertain: it is never re-issued after
a reopen or lost ACK, and only an explicit receipt can record delivery.
"""

from __future__ import annotations

import hashlib
import os
import re
import sqlite3
import uuid
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Callable, Iterator, NoReturn

ACTION = "fake.reply"
SCOPE = "fake:reply"
PENDING, APPROVED, DENIED, EXPIRED, CLAIMED = (
    "pending",
    "approved",
    "denied",
    "expired",
    "claimed",
)
UNSETTLED, DELIVERED = "unsettled", "delivered"

_MAX_TEXT = 1024
_MAX_RECEIPT = 256
_MAX_TTL = 86_400
_MAX_REVISION = 2**63 - 1
_TOKEN = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.:@-]{0,127}")
_DIGEST = re.compile(r"sha256:[0-9a-f]{64}")

_SCHEMA = """
CREATE TABLE IF NOT EXISTS meta (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), version INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS targets (tenant TEXT NOT NULL, target_id TEXT NOT NULL, payload_digest TEXT NOT NULL, version INTEGER NOT NULL CHECK (version > 0), action_revision INTEGER NOT NULL CHECK (action_revision > 0), PRIMARY KEY (tenant, target_id));
CREATE TABLE IF NOT EXISTS grants (tenant TEXT NOT NULL, actor TEXT NOT NULL, target_id TEXT NOT NULL, enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)), revision INTEGER NOT NULL CHECK (revision > 0), PRIMARY KEY (tenant, actor, target_id), FOREIGN KEY (tenant, target_id) REFERENCES targets (tenant, target_id));
CREATE TABLE IF NOT EXISTS approvals (request_id TEXT PRIMARY KEY, tenant TEXT NOT NULL, actor TEXT NOT NULL, target_id TEXT NOT NULL, target_version INTEGER NOT NULL CHECK (target_version > 0), action_revision INTEGER NOT NULL CHECK (action_revision > 0), grant_revision INTEGER NOT NULL CHECK (grant_revision > 0), payload_digest TEXT NOT NULL, status TEXT NOT NULL CHECK (status IN ('pending','approved','denied','expired','claimed')), expires_at TEXT NOT NULL, decided_at TEXT, decided_by TEXT);
CREATE TABLE IF NOT EXISTS claims (claim_id TEXT PRIMARY KEY, request_id TEXT NOT NULL UNIQUE REFERENCES approvals (request_id), tenant TEXT NOT NULL, actor TEXT NOT NULL, target_id TEXT NOT NULL, target_version INTEGER NOT NULL, action_revision INTEGER NOT NULL, grant_revision INTEGER NOT NULL, payload_digest TEXT NOT NULL, text TEXT NOT NULL, settlement TEXT NOT NULL CHECK (settlement IN ('unsettled','delivered')), receipt TEXT, CHECK ((settlement='unsettled' AND receipt IS NULL) OR (settlement='delivered' AND receipt IS NOT NULL)));
CREATE UNIQUE INDEX IF NOT EXISTS claims_target_revision ON claims (tenant, target_id, action_revision);
"""

_TARGET_SQL = "SELECT * FROM targets WHERE tenant = ? AND target_id = ?"
_GRANT_SQL = "SELECT * FROM grants WHERE tenant = ? AND actor = ? AND target_id = ?"
_APPROVAL_SQL = "SELECT * FROM approvals WHERE request_id = ?"
_CLAIM_SQL = "SELECT * FROM claims WHERE claim_id = ?"


class FakeAuthorityError(Exception):
    """Fixed code only; never carries raw payload or metadata values."""

    def __init__(self, code: str):
        self.code = code
        super().__init__(code)


def _fail(code: str) -> NoReturn:
    raise FakeAuthorityError(code)


def _token(value: object, *, code: str = "metadata") -> str:
    if not isinstance(value, str) or _TOKEN.fullmatch(value) is None:
        _fail(code)
    return value


def _positive(value: object, *, code: str = "metadata") -> int:
    if type(value) is not int or not 0 < value <= _MAX_REVISION:
        _fail(code)
    return value


def _payload_bytes(text: object) -> bytes:
    if not isinstance(text, str) or not 0 < len(text) <= _MAX_TEXT:
        _fail("payload")
    if "\x00" in text:
        _fail("payload")
    try:
        return text.encode("utf-8", "strict")
    except UnicodeEncodeError:
        _fail("payload")


def reply_digest(text: object) -> str:
    """Digest the exact validated ``{text: str}`` payload bytes."""

    raw = _payload_bytes(text)
    framed = b"fake.reply.v1\0" + len(raw).to_bytes(8, "big") + raw
    return "sha256:" + hashlib.sha256(framed).hexdigest()


def _receipt(value: object) -> str:
    if not isinstance(value, str) or not 0 < len(value) <= _MAX_RECEIPT:
        _fail("receipt")
    if "\x00" in value:
        _fail("receipt")
    try:
        value.encode("utf-8", "strict")
    except UnicodeEncodeError:
        _fail("receipt")
    return value


def _ttl(value: object, default: int) -> int:
    value = default if value is None else value
    if type(value) is not int or not 0 < value <= _MAX_TTL:
        _fail("ttl")
    return value


def _aware(value: datetime) -> datetime:
    return value.replace(tzinfo=timezone.utc) if value.tzinfo is None else value.astimezone(timezone.utc)


def _iso(value: datetime) -> str:
    return _aware(value).isoformat(timespec="microseconds")


def _parse_iso(value: object) -> datetime:
    try:
        return _aware(datetime.fromisoformat(value))  # type: ignore[arg-type]
    except (TypeError, ValueError):
        _fail("tampered")


def _row(
    connection: sqlite3.Connection, sql: str, params: tuple[object, ...], code: str
) -> sqlite3.Row:
    row = connection.execute(sql, params).fetchone()
    if row is None:
        _fail(code)
    return row


@dataclass(frozen=True)
class Binding:
    tenant: str
    actor: str
    target_id: str
    target_version: int
    action_revision: int
    grant_revision: int
    payload_digest: str

    def __post_init__(self) -> None:
        _token(self.tenant)
        _token(self.actor)
        _token(self.target_id)
        _positive(self.target_version)
        _positive(self.action_revision)
        _positive(self.grant_revision)
        if not isinstance(self.payload_digest, str) or not _DIGEST.fullmatch(
            self.payload_digest
        ):
            _fail("metadata")

    @property
    def digest(self) -> str:
        parts = (
            ACTION,
            SCOPE,
            self.tenant,
            self.actor,
            self.target_id,
            str(self.target_version),
            str(self.action_revision),
            str(self.grant_revision),
            self.payload_digest,
        )
        return "sha256:" + hashlib.sha256("\0".join(parts).encode("ascii")).hexdigest()


@dataclass(frozen=True)
class Target:
    payload_digest: str
    version: int
    action_revision: int


@dataclass(frozen=True)
class Approval:
    request_id: str
    binding: Binding
    status: str
    expires_at: str
    decided_at: str | None = None
    decided_by: str | None = None

@dataclass(frozen=True)
class Claim:
    claim_id: str
    request_id: str
    binding: Binding
    text: str
    settlement: str
    receipt: str | None = None

    @property
    def uncertain(self) -> bool:
        return self.settlement == UNSETTLED


def _binding_from_row(row: sqlite3.Row) -> Binding:
    try:
        return Binding(
            tenant=row["tenant"],
            actor=row["actor"],
            target_id=row["target_id"],
            target_version=row["target_version"],
            action_revision=row["action_revision"],
            grant_revision=row["grant_revision"],
            payload_digest=row["payload_digest"],
        )
    except FakeAuthorityError:
        _fail("tampered")


def _target_from_row(row: sqlite3.Row) -> Target:
    return Target(row["payload_digest"], row["version"], row["action_revision"])


def _approval_from_row(
    row: sqlite3.Row, binding: Binding, status: str | None = None
) -> Approval:
    return Approval(
        row["request_id"],
        binding,
        status or row["status"],
        row["expires_at"],
        row["decided_at"],
        row["decided_by"],
    )


def _claim_from_row(row: sqlite3.Row) -> Claim:
    return Claim(
        row["claim_id"],
        row["request_id"],
        _binding_from_row(row),
        row["text"],
        row["settlement"],
        row["receipt"],
    )


class FakeAuthority:
    """File-backed SQLite fixture for the fixed fake reply action."""

    def __init__(
        self,
        path: str | Path,
        *,
        now_fn: Callable[[], datetime] | None = None,
        default_ttl_seconds: int = 300,
    ):
        self._ttl = _ttl(default_ttl_seconds, 300)
        self._now = now_fn or (lambda: datetime.now(timezone.utc))
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        descriptor = os.open(self.path, os.O_CREAT | os.O_RDWR, 0o600)
        os.close(descriptor)
        os.chmod(self.path, 0o600)
        self._init_schema()

    def close(self) -> None:
        """No-op: each operation owns and closes its own short-lived connection."""

    def _connect(self) -> sqlite3.Connection:
        connection = sqlite3.connect(self.path, timeout=30, isolation_level=None)
        connection.row_factory = sqlite3.Row
        connection.execute("PRAGMA busy_timeout = 30000")
        connection.execute("PRAGMA foreign_keys = ON")
        connection.execute("PRAGMA synchronous = FULL")
        return connection

    def _init_schema(self) -> None:
        connection = self._connect()
        try:
            connection.execute("PRAGMA journal_mode = WAL")
            connection.executescript(_SCHEMA)
            connection.execute("BEGIN IMMEDIATE")
            try:
                connection.execute(
                    "INSERT OR IGNORE INTO meta (singleton, version) VALUES (1, 1)"
                )
                row = _row(
                    connection,
                    "SELECT version FROM meta WHERE singleton = 1",
                    (),
                    "tampered",
                )
                if row["version"] != 1:
                    _fail("tampered")
                connection.execute("COMMIT")
            except BaseException:
                if connection.in_transaction:
                    connection.execute("ROLLBACK")
                raise
        finally:
            connection.close()

    @contextmanager
    def _tx(self) -> Iterator[sqlite3.Connection]:
        connection = self._connect()
        try:
            connection.execute("BEGIN IMMEDIATE")
            try:
                yield connection
            except BaseException:
                if connection.in_transaction:
                    connection.execute("ROLLBACK")
                raise
            else:
                connection.execute("COMMIT")
        finally:
            connection.close()

    def register_target(
        self, *, tenant: str, target_id: str, text: object
    ) -> Target:
        tenant, target_id = _token(tenant), _token(target_id)
        digest = reply_digest(text)
        try:
            with self._tx() as connection:
                connection.execute(
                    "INSERT INTO targets (tenant, target_id, payload_digest, version, action_revision) VALUES (?, ?, ?, 1, 1)",
                    (tenant, target_id, digest),
                )
                row = _row(connection, _TARGET_SQL, (tenant, target_id), "tampered")
        except sqlite3.IntegrityError:
            _fail("target_exists")
        return _target_from_row(row)

    def update_target(
        self, *, tenant: str, target_id: str, text: object
    ) -> Target:
        tenant, target_id = _token(tenant), _token(target_id)
        digest = reply_digest(text)
        with self._tx() as connection:
            row = _row(connection, _TARGET_SQL, (tenant, target_id), "unknown_target")
            if (
                row["version"] >= _MAX_REVISION
                or row["action_revision"] >= _MAX_REVISION
            ):
                _fail("metadata")
            connection.execute(
                "UPDATE targets SET payload_digest = ?, version = version + 1, action_revision = action_revision + 1 WHERE tenant = ? AND target_id = ?",
                (digest, tenant, target_id),
            )
            row = _row(connection, _TARGET_SQL, (tenant, target_id), "tampered")
        return _target_from_row(row)

    def grant(
        self, *, tenant: str, actor: str, target_id: str, enabled: bool = True
    ) -> int:
        tenant, actor, target_id = (
            _token(tenant),
            _token(actor),
            _token(target_id),
        )
        if type(enabled) is not bool:
            _fail("metadata")
        with self._tx() as connection:
            _row(connection, _TARGET_SQL, (tenant, target_id), "unknown_target")
            existing = connection.execute(
                _GRANT_SQL, (tenant, actor, target_id)
            ).fetchone()
            revision = 1 if existing is None else existing["revision"] + 1
            if revision > _MAX_REVISION:
                _fail("metadata")
            connection.execute(
                "INSERT INTO grants (tenant, actor, target_id, enabled, revision) VALUES (?, ?, ?, ?, ?) ON CONFLICT (tenant, actor, target_id) DO UPDATE SET enabled = excluded.enabled, revision = excluded.revision",
                (tenant, actor, target_id, 1 if enabled else 0, revision),
            )
        return revision

    def request(
        self,
        *,
        tenant: str,
        actor: str,
        target_id: str,
        ttl_seconds: int | None = None,
    ) -> Approval:
        tenant, actor, target_id = (
            _token(tenant),
            _token(actor),
            _token(target_id),
        )
        ttl = _ttl(ttl_seconds, self._ttl)
        with self._tx() as connection:
            target = _row(
                connection, _TARGET_SQL, (tenant, target_id), "unknown_target"
            )
            grant = connection.execute(
                _GRANT_SQL, (tenant, actor, target_id)
            ).fetchone()
            if grant is None or grant["enabled"] != 1:
                _fail("unavailable")
            try:
                binding = Binding(
                    tenant,
                    actor,
                    target_id,
                    target["version"],
                    target["action_revision"],
                    grant["revision"],
                    target["payload_digest"],
                )
            except FakeAuthorityError:
                _fail("tampered")
            now = _aware(self._now())
            request_id = f"aar_{uuid.uuid4().hex}"
            expires_at = _iso(now + timedelta(seconds=ttl))
            connection.execute(
                "INSERT INTO approvals (request_id, tenant, actor, target_id, target_version, action_revision, grant_revision, payload_digest, status, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    request_id,
                    binding.tenant,
                    binding.actor,
                    binding.target_id,
                    binding.target_version,
                    binding.action_revision,
                    binding.grant_revision,
                    binding.payload_digest,
                    PENDING,
                    expires_at,
                ),
            )
        return Approval(request_id, binding, PENDING, expires_at)

    def _load_approval(
        self, connection: sqlite3.Connection, request_id: str
    ) -> tuple[sqlite3.Row, Binding]:
        row = _row(connection, _APPROVAL_SQL, (request_id,), "unknown_request")
        return row, _binding_from_row(row)

    def get_request(self, request_id: str) -> Approval:
        connection = self._connect()
        try:
            row, binding = self._load_approval(connection, request_id)
        finally:
            connection.close()
        status = row["status"]
        if status in {PENDING, APPROVED} and _aware(self._now()) >= _parse_iso(
            row["expires_at"]
        ):
            status = EXPIRED
        return _approval_from_row(row, binding, status)

    def decide(
        self,
        request_id: str,
        *,
        actor: str,
        allow: bool,
        expected_digest: str,
        expected_expires_at: str,
    ) -> Approval:
        actor = _token(actor)
        if type(allow) is not bool:
            _fail("metadata")
        if not isinstance(expected_digest, str) or not isinstance(
            expected_expires_at, str
        ):
            _fail("decision_conflict")
        with self._tx() as connection:
            row, binding = self._load_approval(connection, request_id)
            if (
                binding.digest != expected_digest
                or row["expires_at"] != expected_expires_at
            ):
                _fail("decision_conflict")
            status = row["status"]
            now = _aware(self._now())
            if status == CLAIMED:
                _fail("already_claimed")
            if status == EXPIRED:
                _fail("expired")
            if status in {PENDING, APPROVED} and now >= _parse_iso(
                row["expires_at"]
            ):
                _fail("expired")
            if status != PENDING:
                _fail("decision_conflict")
            if binding.actor != actor:
                _fail("decision_conflict")
            target = _row(
                connection, _TARGET_SQL, (binding.tenant, binding.target_id), "mismatch"
            )
            grant = connection.execute(
                _GRANT_SQL,
                (binding.tenant, binding.actor, binding.target_id),
            ).fetchone()
            if grant is None or grant["enabled"] != 1:
                _fail("unavailable")
            if (
                target["version"],
                target["action_revision"],
                target["payload_digest"],
                grant["revision"],
            ) != (
                binding.target_version,
                binding.action_revision,
                binding.payload_digest,
                binding.grant_revision,
            ):
                _fail("mismatch")
            new_status = APPROVED if allow else DENIED
            connection.execute(
                "UPDATE approvals SET status = ?, decided_at = ?, decided_by = ? WHERE request_id = ? AND status = ?",
                (new_status, _iso(now), actor, request_id, PENDING),
            )
            row = _row(connection, _APPROVAL_SQL, (request_id,), "tampered")
            return _approval_from_row(row, binding)

    def _current_binding(
        self,
        connection: sqlite3.Connection,
        stored: Binding,
        text: object,
    ) -> Binding:
        """Recompute the binding from the actual payload and live rows."""

        target = _row(
            connection, _TARGET_SQL, (stored.tenant, stored.target_id), "mismatch"
        )
        grant = connection.execute(
            _GRANT_SQL, (stored.tenant, stored.actor, stored.target_id)
        ).fetchone()
        if grant is None or grant["enabled"] != 1:
            _fail("unavailable")
        digest = reply_digest(text)
        try:
            actual = Binding(
                stored.tenant,
                stored.actor,
                stored.target_id,
                target["version"],
                target["action_revision"],
                grant["revision"],
                digest,
            )
        except FakeAuthorityError:
            _fail("tampered")
        if target["payload_digest"] != actual.payload_digest or actual != stored:
            _fail("mismatch")
        return actual

    def claim(self, request_id: str, *, text: object) -> Claim:
        if not isinstance(text, str):
            _fail("payload")
        try:
            with self._tx() as connection:
                row, stored = self._load_approval(connection, request_id)
                status = row["status"]
                if status == CLAIMED:
                    _fail("already_claimed")
                if status == DENIED:
                    _fail("denied")
                if status == EXPIRED:
                    _fail("expired")
                if status not in {PENDING, APPROVED}:
                    _fail("tampered")
                now = _aware(self._now())
                if now >= _parse_iso(row["expires_at"]):
                    _fail("expired")
                if status == PENDING:
                    _fail("not_approved")
                actual = self._current_binding(connection, stored, text)
                # One target revision is one logical action, independent of
                # approval id, actor, or refreshed grant revision.
                existing = connection.execute(
                    "SELECT 1 FROM claims WHERE tenant = ? AND target_id = ? AND action_revision = ?",
                    (actual.tenant, actual.target_id, actual.action_revision),
                ).fetchone()
                if existing is not None:
                    _fail("already_dispatched")
                claim_id = f"dsp_{uuid.uuid4().hex}"
                connection.execute(
                    "INSERT INTO claims (claim_id, request_id, tenant, actor, target_id, target_version, action_revision, grant_revision, payload_digest, text, settlement) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    (
                        claim_id,
                        request_id,
                        actual.tenant,
                        actual.actor,
                        actual.target_id,
                        actual.target_version,
                        actual.action_revision,
                        actual.grant_revision,
                        actual.payload_digest,
                        text,
                        UNSETTLED,
                    ),
                )
                cursor = connection.execute(
                    "UPDATE approvals SET status = ? WHERE request_id = ? AND status = ?",
                    (CLAIMED, request_id, APPROVED),
                )
                if cursor.rowcount != 1:
                    _fail("already_claimed")
                return Claim(claim_id, request_id, actual, text, UNSETTLED)
        except sqlite3.IntegrityError:
            _fail("already_claimed")

    def record_delivered(self, claim_id: str, receipt: object) -> Claim:
        receipt = _receipt(receipt)
        with self._tx() as connection:
            row = _row(connection, _CLAIM_SQL, (claim_id,), "unknown_claim")
            if row["settlement"] == DELIVERED:
                if row["receipt"] == receipt:
                    return _claim_from_row(row)
                _fail("settlement_conflict")
            if row["settlement"] != UNSETTLED:
                _fail("tampered")
            connection.execute(
                "UPDATE claims SET settlement = ?, receipt = ? WHERE claim_id = ? AND settlement = ?",
                (DELIVERED, receipt, claim_id, UNSETTLED),
            )
            row = _row(connection, _CLAIM_SQL, (claim_id,), "tampered")
            return _claim_from_row(row)

    def get_claim(self, request_id: str) -> Claim | None:
        connection = self._connect()
        try:
            row = connection.execute(
                "SELECT * FROM claims WHERE request_id = ?", (request_id,)
            ).fetchone()
        finally:
            connection.close()
        return None if row is None else _claim_from_row(row)
