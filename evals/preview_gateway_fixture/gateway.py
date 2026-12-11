"""Synthetic, offline preview gateway fixture.

This module is an acceptance fixture for the preview admission and spend
rules. It deliberately has no HTTP listener, no vendor client, no product
route and no real credential. It uses a disposable SQLite file as a real
transactional store, an injected integer clock, and an injected callable that
stands in for a provider. A real caller would replace the callable; the
admission and accounting rules stay the same.

The store keeps only operational metadata: opaque account and request ids,
a keyed fingerprint of the canonical allowlisted request, the model id, the
reserved and settled integer amounts, state timestamps, and keyed hashes of
the synthetic credential and the one-shot dispatch capability. Prompt text
and raw credentials are never persisted or logged.
"""

from __future__ import annotations

import hashlib
import hmac
import json
import os
import re
import secrets
import sqlite3
import uuid
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from typing import Any, TypeGuard

_ACCOUNT_RE = re.compile(r"^[a-z0-9][a-z0-9._-]{2,63}$")
_MODEL_RE = re.compile(r"^[a-z0-9][a-z0-9._-]{0,63}$")
_CREDENTIAL_MIN = 16
_CREDENTIAL_MAX = 128
_TEXT_MAX_CHARS = 4096
_TEXT_MAX_BYTES = 8192
_REQUEST_ID_LENGTH = 36
_SQLITE_MAX_INT = 2**63 - 1
_DEFAULT_CREDENTIAL_TTL_SECONDS = 3600

_SCHEMA = """
CREATE TABLE IF NOT EXISTS accounts (
    account_id TEXT PRIMARY KEY,
    credential_hash TEXT NOT NULL UNIQUE,
    credential_revoked INTEGER NOT NULL DEFAULT 0
        CHECK (credential_revoked IN (0, 1)),
    credential_expires_at INTEGER NOT NULL CHECK (credential_expires_at >= 0),
    grant_limit_units INTEGER,
    grant_expires_at INTEGER,
    paused INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1)),
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS usage (
    account_id TEXT PRIMARY KEY,
    held_units INTEGER NOT NULL DEFAULT 0 CHECK (held_units >= 0),
    spent_units INTEGER NOT NULL DEFAULT 0 CHECK (spent_units >= 0),
    FOREIGN KEY (account_id) REFERENCES accounts(account_id)
);

CREATE TABLE IF NOT EXISTS global_usage (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    limit_units INTEGER NOT NULL CHECK (limit_units >= 0),
    held_units INTEGER NOT NULL DEFAULT 0 CHECK (held_units >= 0),
    spent_units INTEGER NOT NULL DEFAULT 0 CHECK (spent_units >= 0),
    paused INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1))
);

CREATE TABLE IF NOT EXISTS requests (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    model TEXT NOT NULL,
    reserved_units INTEGER NOT NULL CHECK (reserved_units >= 0),
    settled_units INTEGER CHECK (settled_units IS NULL OR settled_units >= 0),
    state TEXT NOT NULL CHECK (
        state IN ('reserved', 'dispatched', 'settled', 'uncertain', 'released')
    ),
    claim_token_hash TEXT,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    dispatched_at INTEGER,
    updated_at INTEGER NOT NULL,
    UNIQUE (account_id, request_id),
    FOREIGN KEY (account_id) REFERENCES accounts(account_id)
);

CREATE INDEX IF NOT EXISTS requests_state_index ON requests(state);
"""


class StoreFailure(Exception):
    """Raised by the fixture's injected store fault hook."""


@dataclass(frozen=True)
class UpstreamRequest:
    request_id: str
    model: str
    text: str = field(repr=False)


@dataclass(frozen=True)
class UpstreamResult:
    text: str
    usage_units: int | None


@dataclass(frozen=True)
class Reservation:
    account_id: str
    request_id: str
    model: str
    text: str = field(repr=False)
    units: int
    token: str = field(repr=False)
    expires_at: int


@dataclass(frozen=True)
class ReserveResult:
    outcome: str
    reason: str | None
    state: str | None
    reservation: Reservation | None


@dataclass(frozen=True)
class ClaimResult:
    outcome: str
    reason: str | None
    state: str | None
    usage_units: int | None
    text: str | None = field(repr=False)


@dataclass(frozen=True)
class ReconcileResult:
    outcome: str
    reason: str | None
    state: str | None
    settled_units: int | None


@dataclass(frozen=True)
class _ParsedRequest:
    request_id: str
    model: str
    text: str = field(repr=False)


def _is_int(value: object) -> TypeGuard[int]:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_int_in_range(value: object, minimum: int = 0) -> bool:
    return _is_int(value) and minimum <= value <= _SQLITE_MAX_INT


def _canonical_request_id(value: object) -> bool:
    if not isinstance(value, str) or len(value) != _REQUEST_ID_LENGTH:
        return False
    try:
        parsed = uuid.UUID(value)
    except (AttributeError, ValueError):
        return False
    return str(parsed) == value


class Gateway:
    """One synthetic preview gateway over a disposable SQLite database.

    ``fault_hook`` is called with a named stage so tests can raise
    :class:`StoreFailure` after a write but before its commit. The stages are
    ``reserve.after_insert``, ``claim.after_dispatch``,
    ``settlement.before_commit``, ``uncertainty.before_commit`` and
    ``reconciliation.before_commit``.
    """

    def __init__(
        self,
        db_path: str | os.PathLike[str],
        *,
        secret: bytes,
        clock: Callable[[], int],
        upstream: Callable[[UpstreamRequest], UpstreamResult],
        global_limit_units: int,
        prices: Mapping[str, int],
        reservation_ttl_seconds: int = 60,
        allow_positive_prices: bool = True,
        free_account_request_limit: int | None = None,
        free_global_request_limit: int | None = None,
        fault_hook: Callable[[str], None] | None = None,
    ) -> None:
        if not isinstance(secret, bytes) or len(secret) < 16:
            raise ValueError("secret must be at least 16 bytes")
        if not callable(clock):
            raise TypeError("clock must be callable")
        if not callable(upstream):
            raise TypeError("upstream must be callable")
        if (
            not _is_int(global_limit_units)
            or not 0 <= global_limit_units <= _SQLITE_MAX_INT
        ):
            raise ValueError("global_limit_units must be a non-negative SQLite integer")
        if not _is_int(reservation_ttl_seconds) or not (
            1 <= reservation_ttl_seconds <= _SQLITE_MAX_INT
        ):
            raise ValueError(
                "reservation_ttl_seconds must be a positive SQLite integer"
            )
        if not isinstance(allow_positive_prices, bool):
            raise TypeError("allow_positive_prices must be a boolean")
        if allow_positive_prices:
            if (
                free_account_request_limit is not None
                or free_global_request_limit is not None
            ):
                raise ValueError(
                    "free request limits require allow_positive_prices=False"
                )
        else:
            for name, value in (
                ("free_account_request_limit", free_account_request_limit),
                ("free_global_request_limit", free_global_request_limit),
            ):
                if value is None:
                    raise ValueError(
                        "free-only mode requires both free_account_request_limit "
                        "and free_global_request_limit"
                    )
                if type(value) is not int or not 1 <= value <= _SQLITE_MAX_INT - 1:
                    raise ValueError(
                        f"{name} must be a positive SQLite integer below the maximum"
                    )
        if not isinstance(prices, Mapping):
            raise TypeError("prices must be a mapping")
        if fault_hook is not None and not callable(fault_hook):
            raise TypeError("fault_hook must be callable")

        validated_prices: dict[str, int] = {}
        for model, price in prices.items():
            if not isinstance(model, str) or _MODEL_RE.fullmatch(model) is None:
                raise ValueError("price model ids must be bounded lowercase text")
            if not _is_int(price) or not 0 <= price <= _SQLITE_MAX_INT:
                raise ValueError("prices must be non-negative SQLite integers")
            validated_prices[model] = price

        self._db_path = os.fspath(db_path)
        self._secret = bytes(secret)
        self._clock = clock
        self._upstream = upstream
        self._global_limit_units = global_limit_units
        self._prices = validated_prices
        self._reservation_ttl_seconds = reservation_ttl_seconds
        self._allow_positive_prices = allow_positive_prices
        self._free_account_request_limit = free_account_request_limit
        self._free_global_request_limit = free_global_request_limit
        self._fault_hook = fault_hook
        self._init_schema()

    # ---------------------------------------------------------------- setup

    def _connect(self) -> sqlite3.Connection:
        connection = sqlite3.connect(
            self._db_path,
            timeout=30,
            isolation_level=None,
        )
        connection.row_factory = sqlite3.Row
        connection.execute("PRAGMA busy_timeout = 30000")
        connection.execute("PRAGMA foreign_keys = ON")
        return connection

    def _init_schema(self) -> None:
        connection = self._connect()
        try:
            connection.execute("PRAGMA journal_mode = WAL")
            connection.executescript(_SCHEMA)
            connection.execute(
                """
                INSERT OR IGNORE INTO global_usage
                    (singleton, limit_units, held_units, spent_units, paused)
                VALUES (1, ?, 0, 0, 0)
                """,
                (self._global_limit_units,),
            )
            persisted = connection.execute(
                "SELECT limit_units FROM global_usage WHERE singleton = 1"
            ).fetchone()
            if (
                persisted is None
                or persisted["limit_units"] != self._global_limit_units
            ):
                raise ValueError(
                    "persisted global limit conflicts with configured policy"
                )
        finally:
            connection.close()

    def register_credential(
        self,
        credential: str,
        account_id: str,
        *,
        expires_at: int | None = None,
    ) -> None:
        """Bind one explicit synthetic opaque credential to one account."""
        if not self._credential_syntax_ok(credential):
            raise ValueError("credential must be bounded visible ASCII text")
        if not self._account_id_ok(account_id):
            raise ValueError("account_id must be bounded lowercase text")
        now = self._now()
        if expires_at is None:
            if now > _SQLITE_MAX_INT - _DEFAULT_CREDENTIAL_TTL_SECONDS:
                raise ValueError("credential expiry exceeds SQLite range")
            expires_at = now + _DEFAULT_CREDENTIAL_TTL_SECONDS
        elif not _is_int_in_range(expires_at):
            raise ValueError("expires_at must be a non-negative SQLite integer")
        connection = self._connect()
        try:
            connection.execute("BEGIN IMMEDIATE")
            try:
                connection.execute(
                    """
                    INSERT INTO accounts
                        (account_id, credential_hash, credential_revoked,
                         credential_expires_at, paused, created_at)
                    VALUES (?, ?, 0, ?, 0, ?)
                    """,
                    (
                        account_id,
                        self._credential_hash(credential),
                        expires_at,
                        now,
                    ),
                )
                connection.execute(
                    """
                    INSERT INTO usage (account_id, held_units, spent_units)
                    VALUES (?, 0, 0)
                    """,
                    (account_id,),
                )
                connection.execute("COMMIT")
            except sqlite3.IntegrityError:
                self._rollback(connection)
                raise ValueError(
                    "account or credential is already registered"
                ) from None
            except Exception:
                self._rollback(connection)
                raise
        finally:
            connection.close()

    def grant(self, account_id: str, *, limit_units: int, expires_at: int) -> None:
        if not self._account_id_ok(account_id):
            raise ValueError("account_id must be bounded lowercase text")
        if not _is_int_in_range(limit_units):
            raise ValueError("limit_units must be a non-negative SQLite integer")
        if not _is_int_in_range(expires_at):
            raise ValueError("expires_at must be a non-negative SQLite integer")
        connection = self._connect()
        try:
            connection.execute("BEGIN IMMEDIATE")
            cursor = connection.execute(
                """
                UPDATE accounts
                SET grant_limit_units = ?, grant_expires_at = ?
                WHERE account_id = ?
                """,
                (limit_units, expires_at, account_id),
            )
            if cursor.rowcount != 1:
                self._rollback(connection)
                raise KeyError(account_id)
            connection.execute("COMMIT")
        except KeyError:
            raise
        except Exception:
            self._rollback(connection)
            raise
        finally:
            connection.close()

    def revoke_credential(self, credential: str) -> None:
        if not self._credential_syntax_ok(credential):
            raise ValueError("credential must be bounded visible ASCII text")
        connection = self._connect()
        try:
            connection.execute("BEGIN IMMEDIATE")
            cursor = connection.execute(
                """
                UPDATE accounts
                SET credential_revoked = 1
                WHERE credential_hash = ?
                """,
                (self._credential_hash(credential),),
            )
            if cursor.rowcount != 1:
                self._rollback(connection)
                raise KeyError("unknown credential")
            connection.execute("COMMIT")
        except KeyError:
            raise
        except Exception:
            self._rollback(connection)
            raise
        finally:
            connection.close()

    def set_paused(self, paused: bool) -> None:
        if not isinstance(paused, bool):
            raise TypeError("paused must be a boolean")
        connection = self._connect()
        try:
            connection.execute("BEGIN IMMEDIATE")
            connection.execute(
                "UPDATE global_usage SET paused = ? WHERE singleton = 1",
                (1 if paused else 0,),
            )
            connection.execute("COMMIT")
        finally:
            connection.close()

    def set_account_paused(self, account_id: str, paused: bool) -> None:
        if not self._account_id_ok(account_id):
            raise ValueError("account_id must be bounded lowercase text")
        if not isinstance(paused, bool):
            raise TypeError("paused must be a boolean")
        connection = self._connect()
        try:
            connection.execute("BEGIN IMMEDIATE")
            cursor = connection.execute(
                "UPDATE accounts SET paused = ? WHERE account_id = ?",
                (1 if paused else 0, account_id),
            )
            if cursor.rowcount != 1:
                self._rollback(connection)
                raise KeyError(account_id)
            connection.execute("COMMIT")
        except KeyError:
            raise
        except Exception:
            self._rollback(connection)
            raise
        finally:
            connection.close()

    # -------------------------------------------------------------- admission

    def sweep_expired(self) -> int:
        """Release abandoned reserved holds under a fresh writer transaction."""
        try:
            connection = self._connect()
        except (OSError, sqlite3.Error):
            return 0
        try:
            connection.execute("BEGIN IMMEDIATE")
            now = self._now()
            released = self._sweep_expired_locked(connection, now)
            connection.execute("COMMIT")
            return released
        except (StoreFailure, ValueError, OverflowError, sqlite3.Error):
            self._rollback(connection)
            return 0
        finally:
            connection.close()

    def reserve(self, credential: str, payload: Mapping[str, Any]) -> ReserveResult:
        """Atomically admit one bounded request or return a stable denial."""
        if not self._credential_syntax_ok(credential):
            return self._reserve_denial("invalid_credential")
        parsed = self._parse_payload(payload)
        if parsed is None:
            return self._reserve_denial("invalid_payload")

        credential_hash = self._credential_hash(credential)
        try:
            connection = self._connect()
        except (OSError, sqlite3.Error):
            return self._reserve_denial("store_failure")
        try:
            connection.execute("BEGIN IMMEDIATE")
            now = self._now()
            if now > _SQLITE_MAX_INT - self._reservation_ttl_seconds:
                self._rollback(connection)
                return self._reserve_denial("store_failure")
            account = connection.execute(
                "SELECT * FROM accounts WHERE credential_hash = ?",
                (credential_hash,),
            ).fetchone()
            if account is None:
                self._rollback(connection)
                return self._reserve_denial("invalid_credential")

            global_state = connection.execute(
                "SELECT * FROM global_usage WHERE singleton = 1"
            ).fetchone()
            if global_state is None:
                self._rollback(connection)
                return self._reserve_denial("store_failure")

            reason = self._gate_reason(account, bool(global_state["paused"]), now)
            if reason is not None:
                self._rollback(connection)
                return self._reserve_denial(reason)

            price = self._prices.get(parsed.model)
            if price is None:
                self._rollback(connection)
                return self._reserve_denial("unknown_price")
            if not self._allow_positive_prices and price > 0:
                self._rollback(connection)
                return self._reserve_denial("price_not_free")

            fingerprint = self._fingerprint(parsed)

            existing = connection.execute(
                """
                SELECT * FROM requests
                WHERE account_id = ? AND request_id = ?
                """,
                (account["account_id"], parsed.request_id),
            ).fetchone()
            if existing is not None:
                # Resolve same-key retries before the opportunistic sweep so a
                # conflict reports the committed state, not a provisional one.
                # No candidate is allocated, so reserve.after_insert does not
                # fire for a duplicate or conflict.
                if not hmac.compare_digest(existing["fingerprint"], fingerprint):
                    self._rollback(connection)
                    return ReserveResult(
                        outcome="conflict",
                        reason="request_id_conflict",
                        state=existing["state"],
                        reservation=None,
                    )
                if existing["state"] == "reserved" and now >= existing["expires_at"]:
                    # An equivalent retry of an expired hold releases only its
                    # own row and commits, so the reported release is durable.
                    if self._release_reserved(connection, existing, now):
                        connection.execute("COMMIT")
                        return ReserveResult(
                            outcome="duplicate",
                            reason=None,
                            state="released",
                            reservation=None,
                        )
                self._rollback(connection)
                return ReserveResult(
                    outcome="duplicate",
                    reason=None,
                    state=existing["state"],
                    reservation=None,
                )

            # New key: release abandoned holds before candidate allocation so
            # expired rows free their request slots and budget immediately.
            self._sweep_expired_locked(connection, now)
            token = secrets.token_hex(32)
            expires_at = now + self._reservation_ttl_seconds
            cursor = connection.execute(
                """
                INSERT INTO requests
                    (account_id, request_id, fingerprint, model,
                     reserved_units, settled_units, state, claim_token_hash,
                     created_at, expires_at, dispatched_at, updated_at)
                VALUES (?, ?, ?, ?, ?, NULL, 'reserved', ?, ?, ?, NULL, ?)
                ON CONFLICT (account_id, request_id) DO NOTHING
                """,
                (
                    account["account_id"],
                    parsed.request_id,
                    fingerprint,
                    parsed.model,
                    price,
                    self._dispatch_token_hash(token),
                    now,
                    expires_at,
                    now,
                ),
            )
            if cursor.rowcount == 0:
                # Defensive only: BEGIN IMMEDIATE serializes same-key writers
                # and the lookup above found no row, so the UNIQUE constraint
                # should not fire. Discard the sweep and fail closed.
                self._rollback(connection)
                return self._reserve_denial("store_failure")

            self._fault("reserve.after_insert")

            # The sweep above changes global held_units after the pause gate
            # read this row, so re-read it before the monetary checks.
            global_state = connection.execute(
                "SELECT * FROM global_usage WHERE singleton = 1"
            ).fetchone()
            if global_state is None:
                self._rollback(connection)
                return self._reserve_denial("store_failure")

            account_usage = connection.execute(
                "SELECT * FROM usage WHERE account_id = ?",
                (account["account_id"],),
            ).fetchone()
            if account_usage is None:
                self._rollback(connection)
                return self._reserve_denial("store_failure")

            if (
                account_usage["spent_units"] + account_usage["held_units"] + price
                > account["grant_limit_units"]
            ):
                self._rollback(connection)
                return self._reserve_denial("budget_exceeded")
            if (
                global_state["spent_units"] + global_state["held_units"] + price
                > global_state["limit_units"]
            ):
                self._rollback(connection)
                return self._reserve_denial("budget_exceeded")
            if self._exceeds_free_request_ceiling(connection, account["account_id"]):
                self._rollback(connection)
                return self._reserve_denial("request_limit_exceeded")

            connection.execute(
                """
                UPDATE usage
                SET held_units = held_units + ?
                WHERE account_id = ?
                """,
                (price, account["account_id"]),
            )
            connection.execute(
                """
                UPDATE global_usage
                SET held_units = held_units + ?
                WHERE singleton = 1
                """,
                (price,),
            )
            connection.execute("COMMIT")

            return ReserveResult(
                outcome="reserved",
                reason=None,
                state="reserved",
                reservation=Reservation(
                    account_id=account["account_id"],
                    request_id=parsed.request_id,
                    model=parsed.model,
                    text=parsed.text,
                    units=price,
                    token=token,
                    expires_at=expires_at,
                ),
            )
        except (StoreFailure, ValueError, OverflowError, sqlite3.Error):
            self._rollback(connection)
            return self._reserve_denial("store_failure")
        finally:
            connection.close()

    def claim(self, credential: str, reservation: Reservation) -> ClaimResult:
        """Recheck, elect one dispatcher, then invoke the injected upstream."""
        if not self._credential_syntax_ok(credential):
            return self._claim_denial("invalid_credential")
        if not self._reservation_syntax_ok(reservation):
            return self._claim_denial("invalid_reservation")

        credential_hash = self._credential_hash(credential)
        expected_token_hash = self._dispatch_token_hash(reservation.token)
        expected_fingerprint = self._fingerprint(
            _ParsedRequest(
                request_id=reservation.request_id,
                model=reservation.model,
                text=reservation.text,
            )
        )
        try:
            connection = self._connect()
        except (OSError, sqlite3.Error):
            return self._claim_denial("store_failure")
        try:
            connection.execute("BEGIN IMMEDIATE")
            now = self._now()
            account = connection.execute(
                "SELECT * FROM accounts WHERE credential_hash = ?",
                (credential_hash,),
            ).fetchone()
            if account is None:
                self._rollback(connection)
                return self._claim_denial("invalid_credential")
            if account["account_id"] != reservation.account_id:
                self._rollback(connection)
                return self._claim_denial("not_owner")

            row = connection.execute(
                """
                SELECT * FROM requests
                WHERE account_id = ? AND request_id = ?
                """,
                (account["account_id"], reservation.request_id),
            ).fetchone()
            if row is None:
                self._rollback(connection)
                return self._claim_denial("no_reservation")
            if not hmac.compare_digest(
                row["claim_token_hash"] or "",
                expected_token_hash,
            ):
                self._rollback(connection)
                return self._claim_denial("not_owner")
            if not hmac.compare_digest(row["fingerprint"], expected_fingerprint):
                self._rollback(connection)
                return self._claim_denial("not_owner")
            if (
                row["model"] != reservation.model
                or row["reserved_units"] != reservation.units
            ):
                self._rollback(connection)
                return self._claim_denial("not_owner")
            if row["state"] != "reserved":
                connection.execute("ROLLBACK")
                return ClaimResult(
                    outcome="already_final",
                    reason=None,
                    state=row["state"],
                    usage_units=row["settled_units"],
                    text=None,
                )

            global_state = connection.execute(
                "SELECT * FROM global_usage WHERE singleton = 1"
            ).fetchone()
            if global_state is None:
                self._rollback(connection)
                return self._claim_denial("store_failure")

            reason = self._gate_reason(account, bool(global_state["paused"]), now)
            if reason is None and now >= row["expires_at"]:
                reason = "expired"
            if reason is None:
                reason = self._policy_denial(row)
            if reason is None:
                account_usage = connection.execute(
                    "SELECT * FROM usage WHERE account_id = ?",
                    (account["account_id"],),
                ).fetchone()
                if account_usage is None:
                    self._rollback(connection)
                    return self._claim_denial("store_failure")
                if (
                    account_usage["spent_units"] + account_usage["held_units"]
                    > account["grant_limit_units"]
                ):
                    reason = "account_limit_exceeded"
                elif (
                    global_state["spent_units"] + global_state["held_units"]
                    > global_state["limit_units"]
                ):
                    reason = "global_limit_exceeded"
            if reason is not None:
                if self._release_reserved(connection, row, now):
                    connection.execute("COMMIT")
                    return ClaimResult(
                        outcome="denied",
                        reason=reason,
                        state="released",
                        usage_units=None,
                        text=None,
                    )
                self._rollback(connection)
                return ClaimResult(
                    outcome="denied",
                    reason="store_failure",
                    state=row["state"],
                    usage_units=None,
                    text=None,
                )

            cursor = connection.execute(
                """
                UPDATE requests
                SET state = 'dispatched', dispatched_at = ?, updated_at = ?
                WHERE account_id = ? AND request_id = ? AND state = 'reserved'
                """,
                (now, now, account["account_id"], reservation.request_id),
            )
            if cursor.rowcount != 1:
                self._rollback(connection)
                return self._claim_denial("not_owner")
            self._fault("claim.after_dispatch")
            connection.execute("COMMIT")
        except (StoreFailure, ValueError, OverflowError, sqlite3.Error):
            self._rollback(connection)
            return ClaimResult(
                outcome="denied",
                reason="store_failure",
                state="reserved",
                usage_units=None,
                text=None,
            )
        finally:
            connection.close()

        try:
            upstream_result = self._upstream(
                UpstreamRequest(
                    request_id=reservation.request_id,
                    model=reservation.model,
                    text=reservation.text,
                )
            )
        except Exception:
            state = self._finalize_uncertain(reservation)
            return ClaimResult(
                outcome="uncertain",
                reason="upstream_error",
                state=state or "dispatched",
                usage_units=None,
                text=None,
            )

        if not isinstance(upstream_result, UpstreamResult):
            state = self._finalize_uncertain(reservation)
            return ClaimResult(
                outcome="uncertain",
                reason="invalid_upstream_result",
                state=state or "dispatched",
                usage_units=None,
                text=None,
            )

        usage = upstream_result.usage_units
        if (
            not isinstance(usage, int)
            or isinstance(usage, bool)
            or usage < 0
            or usage > reservation.units
        ):
            state = self._finalize_uncertain(reservation)
            return ClaimResult(
                outcome="uncertain",
                reason="invalid_upstream_usage",
                state=state or "dispatched",
                usage_units=None,
                text=None,
            )

        if not self._settle(reservation, usage):
            return ClaimResult(
                outcome="uncertain",
                reason="settlement_failed",
                state="dispatched",
                usage_units=None,
                text=None,
            )

        return ClaimResult(
            outcome="dispatched",
            reason=None,
            state="settled",
            usage_units=usage,
            text=upstream_result.text
            if isinstance(upstream_result.text, str)
            else None,
        )

    # ------------------------------------------------------- reconciliation

    def reconcile_uncertain(
        self,
        account_id: str,
        request_id: str,
        usage_units: int,
    ) -> ReconcileResult:
        """Trusted operator/fixture reconciliation of one uncertain row.

        This is deliberately not credential-authorized: it takes opaque
        account/request ids, never a user credential, and never calls the
        upstream. It may only settle an existing ``uncertain`` row with a
        validated integer amount in ``0..reserved_units``. Invalid amounts,
        duplicate reconciliation, wrong accounts and wrong states change
        nothing and cannot refund the conservative charge.
        """
        if not self._account_id_ok(account_id):
            return self._reconcile_denial("invalid_request")
        if not _canonical_request_id(request_id):
            return self._reconcile_denial("invalid_request")
        if not _is_int_in_range(usage_units):
            return self._reconcile_denial("invalid_amount")

        try:
            connection = self._connect()
        except (OSError, sqlite3.Error):
            return self._reconcile_denial("store_failure")
        try:
            connection.execute("BEGIN IMMEDIATE")
            now = self._now()
            row = connection.execute(
                """
                SELECT * FROM requests
                WHERE account_id = ? AND request_id = ?
                """,
                (account_id, request_id),
            ).fetchone()
            if row is None:
                self._rollback(connection)
                return self._reconcile_denial("not_found")
            if row["state"] != "uncertain":
                self._rollback(connection)
                return self._reconcile_denial("not_uncertain")
            if usage_units > row["reserved_units"]:
                self._rollback(connection)
                return self._reconcile_denial("invalid_amount")

            cursor = connection.execute(
                """
                UPDATE requests
                SET state = 'settled', settled_units = ?, updated_at = ?
                WHERE account_id = ? AND request_id = ? AND state = 'uncertain'
                """,
                (usage_units, now, account_id, request_id),
            )
            if cursor.rowcount != 1:
                self._rollback(connection)
                return self._reconcile_denial("not_uncertain")
            connection.execute(
                """
                UPDATE usage
                SET spent_units = spent_units - ? + ?
                WHERE account_id = ?
                """,
                (row["reserved_units"], usage_units, account_id),
            )
            connection.execute(
                """
                UPDATE global_usage
                SET spent_units = spent_units - ? + ?
                WHERE singleton = 1
                """,
                (row["reserved_units"], usage_units),
            )
            self._fault("reconciliation.before_commit")
            connection.execute("COMMIT")
            return ReconcileResult(
                outcome="reconciled",
                reason=None,
                state="settled",
                settled_units=usage_units,
            )
        except (StoreFailure, ValueError, OverflowError, sqlite3.Error):
            self._rollback(connection)
            return self._reconcile_denial("store_failure")
        finally:
            connection.close()

    # ------------------------------------------------------------- inspection

    def inspect_request(
        self, account_id: str, request_id: str
    ) -> dict[str, Any] | None:
        connection = self._connect()
        try:
            row = connection.execute(
                """
                SELECT account_id, request_id, model, reserved_units,
                       settled_units, state, created_at, expires_at,
                       dispatched_at, updated_at
                FROM requests
                WHERE account_id = ? AND request_id = ?
                """,
                (account_id, request_id),
            ).fetchone()
            return dict(row) if row is not None else None
        finally:
            connection.close()

    def inspect_usage(self, account_id: str) -> dict[str, int] | None:
        connection = self._connect()
        try:
            row = connection.execute(
                """
                SELECT usage.held_units, usage.spent_units,
                       accounts.grant_limit_units AS limit_units
                FROM usage
                JOIN accounts ON accounts.account_id = usage.account_id
                WHERE usage.account_id = ?
                """,
                (account_id,),
            ).fetchone()
            return dict(row) if row is not None else None
        finally:
            connection.close()

    def inspect_global_usage(self) -> dict[str, Any]:
        connection = self._connect()
        try:
            row = connection.execute(
                """
                SELECT limit_units, held_units, spent_units, paused
                FROM global_usage
                WHERE singleton = 1
                """
            ).fetchone()
            if row is None:
                return {}
            result = dict(row)
            result["paused"] = bool(result["paused"])
            return result
        finally:
            connection.close()

    # ---------------------------------------------------------------- helpers

    @staticmethod
    def _rollback(connection: sqlite3.Connection) -> None:
        try:
            connection.execute("ROLLBACK")
        except sqlite3.Error:
            pass

    def _now(self) -> int:
        value = self._clock()
        if not _is_int_in_range(value):
            raise ValueError("clock must return a non-negative SQLite integer")
        return value

    def _fault(self, stage: str) -> None:
        if self._fault_hook is not None:
            self._fault_hook(stage)

    def _credential_hash(self, credential: str) -> str:
        return hmac.new(
            self._secret,
            b"credential\0" + credential.encode("ascii"),
            hashlib.sha256,
        ).hexdigest()

    def _dispatch_token_hash(self, token: str) -> str:
        return hmac.new(
            self._secret,
            b"dispatch\0" + token.encode("ascii"),
            hashlib.sha256,
        ).hexdigest()

    def _fingerprint(self, request: _ParsedRequest) -> str:
        canonical = json.dumps(
            {
                "model": request.model,
                "request_id": request.request_id,
                "text": request.text,
            },
            sort_keys=True,
            separators=(",", ":"),
            ensure_ascii=False,
        ).encode("utf-8")
        return hmac.new(
            self._secret,
            b"request\0" + canonical,
            hashlib.sha256,
        ).hexdigest()

    def _gate_reason(
        self,
        account: sqlite3.Row,
        global_paused: bool,
        now: int,
    ) -> str | None:
        if account["credential_revoked"]:
            return "revoked"
        if now >= account["credential_expires_at"]:
            return "credential_expired"
        if account["grant_limit_units"] is None or account["grant_expires_at"] is None:
            return "no_grant"
        if now >= account["grant_expires_at"]:
            return "grant_expired"
        if global_paused:
            return "paused"
        if account["paused"]:
            return "account_paused"
        return None

    def _policy_denial(self, row: sqlite3.Row) -> str | None:
        price = self._prices.get(row["model"])
        if price is None:
            return "unknown_price"
        if price != row["reserved_units"]:
            return "price_changed"
        if not self._allow_positive_prices and price > 0:
            return "price_not_free"
        return None

    def _exceeds_free_request_ceiling(
        self,
        connection: sqlite3.Connection,
        account_id: str,
    ) -> bool:
        """Count committed non-released rows plus the inserted candidate.

        Released rows are the only rows that stop consuming a request slot;
        reserved, dispatched, settled and uncertain rows all count. The
        subqueries count at most ``limit + 1`` matching rows, but may scan
        released rows, so this is for a trial-sized fixture store. The caller
        runs this inside the same ``BEGIN IMMEDIATE`` transaction that inserted
        the candidate, so denial rolls it back and leaves no row or dispatch.
        """
        account_limit = self._free_account_request_limit
        request_limit = self._free_global_request_limit
        if account_limit is None or request_limit is None:
            return False
        row = connection.execute(
            """
            SELECT
                (
                    SELECT COUNT(*) FROM (
                        SELECT 1 FROM requests
                        WHERE account_id = ? AND state <> 'released'
                        LIMIT ?
                    )
                ) AS account_count,
                (
                    SELECT COUNT(*) FROM (
                        SELECT 1 FROM requests
                        WHERE state <> 'released'
                        LIMIT ?
                    )
                ) AS request_count
            """,
            (account_id, account_limit + 1, request_limit + 1),
        ).fetchone()
        if row is None:
            raise sqlite3.DatabaseError("request ceiling probe returned no row")
        return (
            row["account_count"] > account_limit or row["request_count"] > request_limit
        )

    def _release_reserved(
        self,
        connection: sqlite3.Connection,
        row: sqlite3.Row,
        now: int,
    ) -> bool:
        cursor = connection.execute(
            """
            UPDATE requests
            SET state = 'released', updated_at = ?
            WHERE account_id = ? AND request_id = ? AND state = 'reserved'
            """,
            (now, row["account_id"], row["request_id"]),
        )
        if cursor.rowcount != 1:
            return False
        connection.execute(
            """
            UPDATE usage
            SET held_units = held_units - ?
            WHERE account_id = ?
            """,
            (row["reserved_units"], row["account_id"]),
        )
        connection.execute(
            """
            UPDATE global_usage
            SET held_units = held_units - ?
            WHERE singleton = 1
            """,
            (row["reserved_units"],),
        )
        return True

    def _sweep_expired_locked(
        self,
        connection: sqlite3.Connection,
        now: int,
    ) -> int:
        rows = connection.execute(
            """
            SELECT * FROM requests
            WHERE state = 'reserved' AND expires_at <= ?
            """,
            (now,),
        ).fetchall()
        released = 0
        for row in rows:
            if self._release_reserved(connection, row, now):
                released += 1
        return released

    def _settle(self, reservation: Reservation, usage: int) -> bool:
        try:
            connection = self._connect()
        except (OSError, sqlite3.Error):
            return False
        try:
            connection.execute("BEGIN IMMEDIATE")
            now = self._now()
            row = connection.execute(
                """
                SELECT * FROM requests
                WHERE account_id = ? AND request_id = ?
                """,
                (reservation.account_id, reservation.request_id),
            ).fetchone()
            if row is None or row["state"] != "dispatched":
                self._rollback(connection)
                return False
            cursor = connection.execute(
                """
                UPDATE requests
                SET state = 'settled', settled_units = ?, updated_at = ?
                WHERE account_id = ? AND request_id = ? AND state = 'dispatched'
                """,
                (usage, now, reservation.account_id, reservation.request_id),
            )
            if cursor.rowcount != 1:
                self._rollback(connection)
                return False
            connection.execute(
                """
                UPDATE usage
                SET held_units = held_units - ?,
                    spent_units = spent_units + ?
                WHERE account_id = ?
                """,
                (row["reserved_units"], usage, row["account_id"]),
            )
            connection.execute(
                """
                UPDATE global_usage
                SET held_units = held_units - ?,
                    spent_units = spent_units + ?
                WHERE singleton = 1
                """,
                (row["reserved_units"], usage),
            )
            self._fault("settlement.before_commit")
            connection.execute("COMMIT")
            return True
        except (StoreFailure, ValueError, OverflowError, sqlite3.Error):
            self._rollback(connection)
            return False
        finally:
            connection.close()

    def _finalize_uncertain(
        self,
        reservation: Reservation,
    ) -> str | None:
        try:
            connection = self._connect()
        except (OSError, sqlite3.Error):
            return None
        try:
            connection.execute("BEGIN IMMEDIATE")
            now = self._now()
            row = connection.execute(
                """
                SELECT * FROM requests
                WHERE account_id = ? AND request_id = ?
                """,
                (reservation.account_id, reservation.request_id),
            ).fetchone()
            if row is None:
                self._rollback(connection)
                return None
            if row["state"] != "dispatched":
                connection.execute("ROLLBACK")
                return row["state"]
            cursor = connection.execute(
                """
                UPDATE requests
                SET state = 'uncertain', updated_at = ?
                WHERE account_id = ? AND request_id = ? AND state = 'dispatched'
                """,
                (now, reservation.account_id, reservation.request_id),
            )
            if cursor.rowcount != 1:
                self._rollback(connection)
                return None
            connection.execute(
                """
                UPDATE usage
                SET held_units = held_units - ?,
                    spent_units = spent_units + ?
                WHERE account_id = ?
                """,
                (row["reserved_units"], row["reserved_units"], row["account_id"]),
            )
            connection.execute(
                """
                UPDATE global_usage
                SET held_units = held_units - ?,
                    spent_units = spent_units + ?
                WHERE singleton = 1
                """,
                (row["reserved_units"], row["reserved_units"]),
            )
            self._fault("uncertainty.before_commit")
            connection.execute("COMMIT")
            return "uncertain"
        except (StoreFailure, ValueError, OverflowError, sqlite3.Error):
            self._rollback(connection)
            return None
        finally:
            connection.close()

    @staticmethod
    def _reservation_syntax_ok(reservation: object) -> bool:
        if not isinstance(reservation, Reservation):
            return False
        if not isinstance(reservation.account_id, str):
            return False
        if not isinstance(reservation.request_id, str):
            return False
        if not isinstance(reservation.model, str):
            return False
        if not isinstance(reservation.text, str):
            return False
        if not _is_int_in_range(reservation.units):
            return False
        if not isinstance(reservation.token, str) or not reservation.token.isascii():
            return False
        return _is_int_in_range(reservation.expires_at)

    @staticmethod
    def _credential_syntax_ok(credential: object) -> bool:
        if not isinstance(credential, str):
            return False
        if not _CREDENTIAL_MIN <= len(credential) <= _CREDENTIAL_MAX:
            return False
        return all(33 <= ord(character) <= 126 for character in credential)

    @staticmethod
    def _account_id_ok(account_id: object) -> bool:
        return (
            isinstance(account_id, str)
            and _ACCOUNT_RE.fullmatch(account_id) is not None
        )

    @staticmethod
    def _parse_payload(payload: object) -> _ParsedRequest | None:
        if not isinstance(payload, dict):
            return None
        if set(payload) != {"request_id", "model", "text"}:
            return None

        request_id = payload["request_id"]
        model = payload["model"]
        text = payload["text"]

        if not _canonical_request_id(request_id):
            return None

        if not isinstance(model, str) or _MODEL_RE.fullmatch(model) is None:
            return None

        if not isinstance(text, str) or not 1 <= len(text) <= _TEXT_MAX_CHARS:
            return None
        try:
            encoded = text.encode("utf-8")
        except UnicodeEncodeError:
            return None
        if len(encoded) > _TEXT_MAX_BYTES:
            return None
        for character in text:
            code = ord(character)
            if code == 0 or code == 0x7F or 0x7F <= code <= 0x9F:
                return None
            if code < 0x20 and character not in "\n\t\r":
                return None

        return _ParsedRequest(request_id=request_id, model=model, text=text)

    @staticmethod
    def _reserve_denial(reason: str) -> ReserveResult:
        return ReserveResult(
            outcome="denied",
            reason=reason,
            state=None,
            reservation=None,
        )

    @staticmethod
    def _claim_denial(reason: str) -> ClaimResult:
        return ClaimResult(
            outcome="denied",
            reason=reason,
            state=None,
            usage_units=None,
            text=None,
        )

    @staticmethod
    def _reconcile_denial(reason: str) -> ReconcileResult:
        return ReconcileResult(
            outcome="rejected",
            reason=reason,
            state=None,
            settled_units=None,
        )
