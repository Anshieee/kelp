"""Offline acceptance tests for the synthetic preview gateway fixture.

Nothing here reaches a network, a real account, a provider, a vendor endpoint
or a billing service. The upstream is a counted Python callable, the store is
a disposable SQLite file, and the clock is injected.
"""

from __future__ import annotations

import io
import logging
import sqlite3
import tempfile
import threading
import unittest
import uuid
from collections.abc import Callable
from contextlib import closing
from dataclasses import replace
from pathlib import Path
from typing import Any

# `unittest discover -s evals/preview_gateway_fixture` puts this directory on
# sys.path; the fixture is deliberately not a package, so mypy cannot resolve
# the module and treats these names as Any (as it always has here).
from gateway import (  # type: ignore[import-not-found]
    Gateway,
    Reservation,
    StoreFailure,
    UpstreamRequest,
    UpstreamResult,
)


class FakeClock:
    def __init__(self, now: int) -> None:
        self.now = now

    def __call__(self) -> int:
        return self.now

    def advance(self, seconds: int) -> None:
        self.now += seconds


class CountingUpstream:
    def __init__(
        self,
        *,
        usage_units: int | None = 3,
        text: str = "synthetic reply",
        on_call: Callable[[], None] | None = None,
    ) -> None:
        self.usage_units = usage_units
        self.text = text
        self.calls = 0
        self.requests: list[UpstreamRequest] = []
        self.error: Exception | None = None
        self.on_call = on_call

    def __call__(self, request: UpstreamRequest) -> UpstreamResult:
        self.calls += 1
        self.requests.append(request)
        if self.on_call is not None:
            self.on_call()
        if self.error is not None:
            raise self.error
        return UpstreamResult(text=self.text, usage_units=self.usage_units)


class BeginSignal:
    def __init__(self, connection: sqlite3.Connection, event: threading.Event) -> None:
        self._connection = connection
        self._event = event

    def execute(self, sql: str, parameters=()):
        if sql.strip().upper().startswith("BEGIN IMMEDIATE"):
            self._event.set()
        return self._connection.execute(sql, parameters)

    def close(self) -> None:
        self._connection.close()

    def __getattr__(self, name: str):
        return getattr(self._connection, name)


class GatewayTest(unittest.TestCase):
    PRICE = 5
    LIMIT = 100
    MODEL = "synthetic-text-1"
    SECRET = b"synthetic-preview-secret-0001"

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="kelp-preview-gateway-")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        self.db_path = self.root / "gateway.sqlite3"
        self.clock = FakeClock(1_000_000)
        self.upstream = CountingUpstream()
        self.credential = "cred-alpha-0000-0001"
        self.account = "acct-alpha-0001"

    def make_gateway(
        self,
        *,
        prices: dict[str, int] | None = None,
        global_limit: int = 1000,
        allow_positive: bool = True,
        free_account_limit: int | None = None,
        free_global_limit: int | None = None,
        fault_hook=None,
        upstream: CountingUpstream | None = None,
        reservation_ttl: int = 60,
    ) -> Gateway:
        return Gateway(
            self.db_path,
            secret=self.SECRET,
            clock=self.clock,
            upstream=self.upstream if upstream is None else upstream,
            global_limit_units=global_limit,
            prices={self.MODEL: self.PRICE} if prices is None else prices,
            reservation_ttl_seconds=reservation_ttl,
            allow_positive_prices=allow_positive,
            free_account_request_limit=free_account_limit,
            free_global_request_limit=free_global_limit,
            fault_hook=fault_hook,
        )

    def make_free_gateway(
        self,
        *,
        account_limit: int = 2,
        request_limit: int = 10,
        spend_limit: int = 1000,
        prices: dict[str, int] | None = None,
        upstream: CountingUpstream | None = None,
        fault_hook=None,
    ) -> Gateway:
        return self.make_gateway(
            prices={self.MODEL: 0} if prices is None else prices,
            global_limit=spend_limit,
            allow_positive=False,
            free_account_limit=account_limit,
            free_global_limit=request_limit,
            upstream=upstream,
            fault_hook=fault_hook,
        )

    def seed(
        self,
        gateway: Gateway,
        *,
        credential: str | None = None,
        account: str | None = None,
        limit: int = LIMIT,
        expires_in: int = 1000,
        credential_expires_in: int = 1000,
    ) -> None:
        credential = self.credential if credential is None else credential
        account = self.account if account is None else account
        gateway.register_credential(
            credential,
            account,
            expires_at=self.clock.now + credential_expires_in,
        )
        gateway.grant(
            account,
            limit_units=limit,
            expires_at=self.clock.now + expires_in,
        )

    @staticmethod
    def rid(number: int) -> str:
        return str(uuid.UUID(int=number))

    def payload(
        self,
        number: int,
        *,
        text: str = "hello synthetic world",
        model: str | None = None,
    ) -> dict[str, object]:
        return {
            "request_id": self.rid(number),
            "model": self.MODEL if model is None else model,
            "text": text,
        }

    def race(self, *operations):
        barrier = threading.Barrier(len(operations))
        results = [None] * len(operations)
        errors: list[BaseException] = []

        def worker(index: int, operation) -> None:
            try:
                barrier.wait(timeout=10)
                results[index] = operation()
            except BaseException as exc:
                errors.append(exc)

        threads = [
            threading.Thread(target=worker, args=(index, operation))
            for index, operation in enumerate(operations)
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=30)
        if any(thread.is_alive() for thread in threads):
            self.fail("concurrent operation did not finish")
        if errors:
            raise errors[0]
        return results

    def assertDenied(self, result, reason: str, *, upstream=None) -> None:
        self.assertEqual("denied", result.outcome)
        self.assertEqual(reason, result.reason)
        observed = self.upstream if upstream is None else upstream
        self.assertEqual(0, observed.calls)

    def run_blocked_on_begin(self, gateway: Gateway, operation, advance: int):
        """Hold the writer lock, start the operation, then advance the clock."""
        event = threading.Event()
        original_connect = gateway._connect

        def connect():
            return BeginSignal(original_connect(), event)

        gateway._connect = connect
        holder = sqlite3.connect(self.db_path, timeout=30, isolation_level=None)
        holder.execute("BEGIN IMMEDIATE")
        results = []
        errors: list[BaseException] = []

        def worker() -> None:
            try:
                results.append(operation())
            except BaseException as exc:
                errors.append(exc)

        thread = threading.Thread(target=worker)
        thread.start()
        try:
            self.assertTrue(
                event.wait(timeout=5),
                "operation did not reach BEGIN IMMEDIATE",
            )
            self.clock.advance(advance)
        finally:
            holder.execute("ROLLBACK")
            holder.close()
            thread.join(timeout=10)
            gateway._connect = original_connect
        self.assertFalse(thread.is_alive(), "operation did not finish")
        if errors:
            raise errors[0]
        return results[0]

    def test_reserve_then_claim_settles_validated_usage(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)

        reserved = gateway.reserve(self.credential, self.payload(1))
        self.assertEqual("reserved", reserved.outcome)
        self.assertIsNone(reserved.reason)
        self.assertEqual("reserved", reserved.state)
        self.assertIsNotNone(reserved.reservation)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(
            {"held_units": self.PRICE, "spent_units": 0, "limit_units": self.LIMIT},
            gateway.inspect_usage(self.account),
        )

        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("dispatched", claimed.outcome)
        self.assertEqual("settled", claimed.state)
        self.assertEqual(3, claimed.usage_units)
        self.assertEqual("synthetic reply", claimed.text)
        self.assertEqual(1, self.upstream.calls)
        self.assertEqual(self.rid(1), self.upstream.requests[0].request_id)

        row = gateway.inspect_request(self.account, self.rid(1))
        self.assertEqual("settled", row["state"])
        self.assertEqual(self.PRICE, row["reserved_units"])
        self.assertEqual(3, row["settled_units"])
        self.assertEqual(
            {"held_units": 0, "spent_units": 3, "limit_units": self.LIMIT},
            gateway.inspect_usage(self.account),
        )

    def test_credential_and_grant_denials_never_reach_upstream(self) -> None:
        gateway = self.make_gateway()

        self.assertDenied(
            gateway.reserve("cred-unknown-0000-0001", self.payload(10)),
            "invalid_credential",
        )
        gateway.register_credential(self.credential, self.account)
        self.assertDenied(
            gateway.reserve(self.credential, self.payload(11)),
            "no_grant",
        )

        gateway.grant(
            self.account,
            limit_units=self.LIMIT,
            expires_at=self.clock.now + 100,
        )
        gateway.revoke_credential(self.credential)
        self.assertDenied(
            gateway.reserve(self.credential, self.payload(12)),
            "revoked",
        )

        expired_credential = "cred-expired-0000-0001"
        expired_account = "acct-expired-0001"
        gateway.register_credential(expired_credential, expired_account)
        gateway.grant(
            expired_account,
            limit_units=self.LIMIT,
            expires_at=self.clock.now,
        )
        self.assertDenied(
            gateway.reserve(expired_credential, self.payload(13)),
            "grant_expired",
        )

    def test_pause_denials_never_reach_upstream(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)

        gateway.set_paused(True)
        self.assertDenied(
            gateway.reserve(self.credential, self.payload(20)),
            "paused",
        )
        gateway.set_paused(False)
        gateway.set_account_paused(self.account, True)
        self.assertDenied(
            gateway.reserve(self.credential, self.payload(21)),
            "account_paused",
        )
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_account_budget_denial_never_reaches_upstream(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway, limit=self.PRICE - 1)
        self.assertDenied(
            gateway.reserve(self.credential, self.payload(22)),
            "budget_exceeded",
        )
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(22)))
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_global_budget_denial_never_reaches_upstream(self) -> None:
        gateway = self.make_gateway(global_limit=self.PRICE - 1)
        self.seed(gateway)
        self.assertDenied(
            gateway.reserve(self.credential, self.payload(23)),
            "budget_exceeded",
        )
        self.assertEqual(0, gateway.inspect_global_usage()["held_units"])

    def test_unknown_model_price_never_reaches_upstream(self) -> None:
        gateway = self.make_gateway(prices={})
        self.seed(gateway)
        self.assertDenied(
            gateway.reserve(self.credential, self.payload(24)),
            "unknown_price",
        )
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(24)))

    def test_malformed_payload_is_denied_before_store_and_upstream(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        cases = {
            "not a mapping": [],
            "not a uuid": {**self.payload(30), "request_id": "not-a-uuid"},
            "uppercase uuid": {
                **self.payload(31),
                "request_id": self.rid(31).upper(),
            },
            "missing model": {
                "request_id": self.rid(32),
                "text": "hello synthetic world",
            },
            "extra field": {**self.payload(33), "extra": 1},
            "empty text": {**self.payload(34), "text": ""},
            "text nul": {**self.payload(35), "text": "a\x00b"},
            "text control": {**self.payload(36), "text": "a\x01b"},
            "text too long": {**self.payload(37), "text": "x" * 4097},
            "text not a string": {**self.payload(38), "text": 5},
            "model not a string": {**self.payload(39), "model": 5},
        }
        for label, payload in cases.items():
            with self.subTest(label=label):
                self.assertDenied(
                    gateway.reserve(self.credential, payload),
                    "invalid_payload",
                )
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_equivalent_duplicate_never_increments_or_dispatches(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)

        first = gateway.reserve(self.credential, self.payload(40))
        self.assertEqual("reserved", first.outcome)
        second = gateway.reserve(self.credential, self.payload(40))
        self.assertEqual("duplicate", second.outcome)
        self.assertEqual("reserved", second.state)
        self.assertIsNone(second.reservation)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])

        claimed = gateway.claim(self.credential, first.reservation)
        self.assertEqual("dispatched", claimed.outcome)
        self.assertEqual(1, self.upstream.calls)

        third = gateway.reserve(self.credential, self.payload(40))
        self.assertEqual("duplicate", third.outcome)
        self.assertEqual("settled", third.state)
        self.assertIsNone(third.reservation)
        self.assertEqual(1, self.upstream.calls)
        self.assertEqual(3, gateway.inspect_usage(self.account)["spent_units"])
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_changed_payload_for_same_request_id_conflicts(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)

        first = gateway.reserve(self.credential, self.payload(41, text="first text"))
        self.assertEqual("reserved", first.outcome)
        conflict = gateway.reserve(
            self.credential,
            self.payload(41, text="changed text"),
        )
        self.assertEqual("conflict", conflict.outcome)
        self.assertEqual("request_id_conflict", conflict.reason)
        self.assertIsNone(conflict.reservation)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])

    def test_concurrent_same_key_reserves_once(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        payload = self.payload(42)

        results = self.race(
            lambda: gateway.reserve(self.credential, payload),
            lambda: gateway.reserve(self.credential, payload),
        )
        self.assertEqual(
            ["duplicate", "reserved"],
            sorted(result.outcome for result in results),
        )
        reservations = [
            result.reservation for result in results if result.reservation is not None
        ]
        self.assertEqual(1, len(reservations))
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])

        claimed = gateway.claim(self.credential, reservations[0])
        self.assertEqual("dispatched", claimed.outcome)
        self.assertEqual(1, self.upstream.calls)

    def test_concurrent_claim_dispatches_once(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(43))

        results = self.race(
            lambda: gateway.claim(self.credential, reserved.reservation),
            lambda: gateway.claim(self.credential, reserved.reservation),
        )
        self.assertEqual(
            ["already_final", "dispatched"],
            sorted(result.outcome for result in results),
        )
        self.assertEqual(1, self.upstream.calls)
        self.assertEqual(
            "settled", gateway.inspect_request(self.account, self.rid(43))["state"]
        )

    def test_accounts_are_isolated_for_same_request_id(self) -> None:
        gateway = self.make_gateway()
        other_credential = "cred-beta-0000-0001"
        other_account = "acct-beta-0001"
        self.seed(gateway)
        self.seed(
            gateway,
            credential=other_credential,
            account=other_account,
        )
        payload = self.payload(44)

        left = gateway.reserve(self.credential, payload)
        right = gateway.reserve(other_credential, payload)
        self.assertEqual("reserved", left.outcome)
        self.assertEqual("reserved", right.outcome)
        self.assertEqual(0, self.upstream.calls)

        first = gateway.claim(self.credential, left.reservation)
        second = gateway.claim(other_credential, right.reservation)
        self.assertEqual("dispatched", first.outcome)
        self.assertEqual("dispatched", second.outcome)
        self.assertEqual(2, self.upstream.calls)
        self.assertEqual(3, gateway.inspect_usage(self.account)["spent_units"])
        self.assertEqual(3, gateway.inspect_usage(other_account)["spent_units"])

    def test_revoking_one_account_does_not_affect_another(self) -> None:
        gateway = self.make_gateway()
        other_credential = "cred-beta-0000-0001"
        other_account = "acct-beta-0001"
        self.seed(gateway)
        self.seed(
            gateway,
            credential=other_credential,
            account=other_account,
        )
        left = gateway.reserve(self.credential, self.payload(45))
        right = gateway.reserve(other_credential, self.payload(46))

        gateway.revoke_credential(self.credential)
        refused = gateway.claim(self.credential, left.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("revoked", refused.reason)
        self.assertEqual("released", refused.state)
        self.assertEqual(0, self.upstream.calls)

        accepted = gateway.claim(other_credential, right.reservation)
        self.assertEqual("dispatched", accepted.outcome)
        self.assertEqual(1, self.upstream.calls)
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(3, gateway.inspect_usage(other_account)["spent_units"])

    def test_concurrent_unique_requests_near_account_cap_reserve_exactly_one(
        self,
    ) -> None:
        gateway = self.make_gateway()
        self.seed(gateway, limit=self.PRICE * 2)
        first = gateway.reserve(self.credential, self.payload(47))
        self.assertEqual("reserved", first.outcome)

        results = self.race(
            lambda: gateway.reserve(self.credential, self.payload(48)),
            lambda: gateway.reserve(self.credential, self.payload(49)),
        )
        self.assertEqual(
            ["denied", "reserved"],
            sorted(result.outcome for result in results),
        )
        denied = next(result for result in results if result.outcome == "denied")
        self.assertEqual("budget_exceeded", denied.reason)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(
            self.PRICE * 2,
            gateway.inspect_usage(self.account)["held_units"],
        )

    def test_concurrent_accounts_near_global_cap_reserve_exactly_one(self) -> None:
        gateway = self.make_gateway(global_limit=self.PRICE * 2)
        other_credential = "cred-beta-0000-0001"
        other_account = "acct-beta-0001"
        self.seed(gateway)
        self.seed(
            gateway,
            credential=other_credential,
            account=other_account,
        )
        first = gateway.reserve(self.credential, self.payload(50))
        self.assertEqual("reserved", first.outcome)

        results = self.race(
            lambda: gateway.reserve(self.credential, self.payload(51)),
            lambda: gateway.reserve(other_credential, self.payload(52)),
        )
        self.assertEqual(
            ["denied", "reserved"],
            sorted(result.outcome for result in results),
        )
        denied = next(result for result in results if result.outcome == "denied")
        self.assertEqual("budget_exceeded", denied.reason)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(
            self.PRICE * 2,
            gateway.inspect_global_usage()["held_units"],
        )

    def test_separate_gateways_race_two_accounts_for_one_free_request_slot(
        self,
    ) -> None:
        other_credential = "cred-beta-0000-0001"
        other_account = "acct-beta-0001"
        other_upstream = CountingUpstream(usage_units=0)
        left = self.make_free_gateway(
            account_limit=3,
            request_limit=1,
            spend_limit=0,
        )
        right = self.make_free_gateway(
            account_limit=3,
            request_limit=1,
            spend_limit=0,
            upstream=other_upstream,
        )
        self.seed(left, limit=0)
        self.seed(
            left,
            credential=other_credential,
            account=other_account,
            limit=0,
        )

        results = self.race(
            lambda: left.reserve(self.credential, self.payload(71)),
            lambda: right.reserve(other_credential, self.payload(72)),
        )
        self.assertEqual(
            ["denied", "reserved"],
            sorted(result.outcome for result in results),
        )
        admitted = next(result for result in results if result.outcome == "reserved")
        denied = next(result for result in results if result.outcome == "denied")
        self.assertEqual("request_limit_exceeded", denied.reason)
        self.assertIsNone(denied.state)
        self.assertIsNone(denied.reservation)
        self.assertEqual(0, admitted.reservation.units)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(0, other_upstream.calls)
        self.assertEqual(
            {
                "limit_units": 0,
                "held_units": 0,
                "spent_units": 0,
                "paused": False,
            },
            right.inspect_global_usage(),
        )

        with closing(sqlite3.connect(self.db_path)) as connection:
            rows = connection.execute(
                "SELECT account_id, request_id, state, reserved_units FROM requests"
            ).fetchall()
        self.assertEqual(
            [
                (
                    admitted.reservation.account_id,
                    admitted.reservation.request_id,
                    "reserved",
                    0,
                )
            ],
            [tuple(row) for row in rows],
        )

        denied_account = (
            other_account
            if admitted.reservation.account_id == self.account
            else self.account
        )
        denied_request = self.rid(72 if denied_account == other_account else 71)
        self.assertIsNone(right.inspect_request(denied_account, denied_request))
        self.assertEqual(0, right.inspect_usage(denied_account)["held_units"])

    def test_pause_after_reservation_releases_without_dispatch(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)

        first = gateway.reserve(self.credential, self.payload(53))
        gateway.set_paused(True)
        refused = gateway.claim(self.credential, first.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("paused", refused.reason)
        self.assertEqual("released", refused.state)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(
            "released", gateway.inspect_request(self.account, self.rid(53))["state"]
        )
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

        gateway.set_paused(False)
        second = gateway.reserve(self.credential, self.payload(54))
        gateway.set_account_paused(self.account, True)
        refused = gateway.claim(self.credential, second.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("account_paused", refused.reason)
        self.assertEqual("released", refused.state)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(0, gateway.inspect_global_usage()["held_units"])

    def test_revoke_after_reservation_releases_without_dispatch(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(55))

        gateway.revoke_credential(self.credential)
        refused = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("revoked", refused.reason)
        self.assertEqual("released", refused.state)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_committed_revoke_denies_retained_capability_after_reopen(self) -> None:
        serving = self.make_gateway()
        self.seed(serving)
        retained = self.credential
        settled_payload = self.payload(550)
        settled = serving.reserve(retained, settled_payload)
        self.assertEqual("reserved", settled.outcome)
        delivered = serving.claim(retained, settled.reservation)
        self.assertEqual(
            ("dispatched", "settled", 3),
            (delivered.outcome, delivered.state, delivered.usage_units),
        )
        settled_row = serving.inspect_request(self.account, self.rid(550))
        self.assertEqual("settled", settled_row["state"])
        self.assertEqual(3, settled_row["settled_units"])

        pending = serving.reserve(retained, self.payload(551))
        self.assertEqual("reserved", pending.outcome)
        self.assertEqual(1, self.upstream.calls)
        self.assert_usage_totals(serving, held=5, spent=3)

        management = self.make_gateway()
        management.revoke_credential(retained)
        stages: list[str] = []
        # Recreate the serving Gateway with the same store and key, not seed().
        serving = self.make_gateway(fault_hook=stages.append)
        refused = serving.claim(retained, pending.reservation)
        self.assertEqual(
            ("denied", "revoked", "released"),
            (refused.outcome, refused.reason, refused.state),
        )
        self.assertIsNone(refused.usage_units)
        self.assertTrue(refused.text is None, "denial returned text")
        released_row = serving.inspect_request(self.account, self.rid(551))
        self.assertEqual("released", released_row["state"])
        self.assertIsNone(released_row["dispatched_at"])
        self.assertIsNone(released_row["settled_units"])
        self.assertEqual(1, self.upstream.calls)
        self.assert_usage_totals(serving, held=0, spent=3)

        for number, payload in ((552, self.payload(552)), (550, settled_payload)):
            with self.subTest(request_number=number):
                self.assert_revoked_reserve(serving, retained, payload)
        self.assertNotIn("reserve.after_insert", stages)
        self.assertIsNone(serving.inspect_request(self.account, self.rid(552)))
        self.assertEqual(
            settled_row, serving.inspect_request(self.account, self.rid(550))
        )
        self.assertEqual(
            released_row, serving.inspect_request(self.account, self.rid(551))
        )
        self.assertEqual(1, self.upstream.calls)
        self.assert_usage_totals(serving, held=0, spent=3)

    def test_dispatch_committed_before_revoke_can_settle(self) -> None:
        management = self.make_gateway()
        self.seed(management)
        retained = self.credential
        observed_at_entry = []

        def revoke_at_fake_entry() -> None:
            observed_at_entry.append(
                management.inspect_request(self.account, self.rid(553))
            )
            management.revoke_credential(retained)

        self.upstream.on_call = revoke_at_fake_entry
        serving = self.make_gateway()
        reserved = serving.reserve(retained, self.payload(553))
        self.assertEqual("reserved", reserved.outcome)
        self.assert_usage_totals(serving, held=5, spent=0)
        self.clock.advance(1)

        delivered = serving.claim(retained, reserved.reservation)
        self.assertEqual(1, len(observed_at_entry))
        row = observed_at_entry[0]
        self.assertIsNotNone(row)
        self.assertEqual("dispatched", row["state"])
        self.assertEqual(self.clock.now, row["dispatched_at"])
        self.assertIsNone(row["settled_units"])
        self.assertEqual(
            ("dispatched", "settled", 3),
            (delivered.outcome, delivered.state, delivered.usage_units),
        )
        settled_row = management.inspect_request(self.account, self.rid(553))
        self.assertEqual("settled", settled_row["state"])
        self.assertEqual(3, settled_row["settled_units"])
        self.assert_usage_totals(management, held=0, spent=3)

        # A later denial uses the same serving object, not a reset of its state.
        self.assert_revoked_reserve(serving, retained, self.payload(554))
        self.assertIsNone(management.inspect_request(self.account, self.rid(554)))
        self.assertEqual(1, self.upstream.calls)
        self.assert_usage_totals(management, held=0, spent=3)

    def test_unconfirmed_revoke_is_resolved_by_store_and_idempotent_retry(self) -> None:
        management = self.make_gateway()
        self.seed(management)
        retained = self.credential

        def revoke_with_lost_ack(gateway: Gateway, *, delivered: bool) -> None:
            if delivered:
                gateway.revoke_credential(retained)
            raise TimeoutError("synthetic revocation timeout")

        def stored_revocation() -> tuple[int] | None:
            with closing(sqlite3.connect(self.db_path)) as connection:
                return connection.execute(
                    "SELECT credential_revoked FROM accounts WHERE account_id = ?",
                    (self.account,),
                ).fetchone()

        # Two modeled outcomes give the same caller-visible timeout. Neither
        # authorizes inference; inspect the store, then retry only management.
        with self.assertRaisesRegex(TimeoutError, "^synthetic revocation timeout$"):
            revoke_with_lost_ack(management, delivered=False)
        self.assertEqual((0,), stored_revocation())

        with self.assertRaisesRegex(TimeoutError, "^synthetic revocation timeout$"):
            revoke_with_lost_ack(self.make_gateway(), delivered=True)
        # Verify the committed bit independently of any Gateway object or cache.
        self.assertEqual((1,), stored_revocation())
        # These are denial probes through a fresh Gateway, not a client resume.
        reopened = self.make_gateway()
        self.assert_revoked_reserve(reopened, retained, self.payload(555))
        self.assertIsNone(reopened.inspect_request(self.account, self.rid(555)))
        self.assert_usage_totals(reopened, held=0, spent=0)

        self.make_gateway().revoke_credential(retained)
        reopened = self.make_gateway()
        self.assert_revoked_reserve(reopened, retained, self.payload(556))
        self.assertIsNone(reopened.inspect_request(self.account, self.rid(556)))
        self.assertEqual(0, self.upstream.calls)
        self.assert_usage_totals(reopened, held=0, spent=0)

    def assert_revoked_reserve(
        self, gateway: Gateway, retained: str, payload: dict[str, object]
    ) -> None:
        result = gateway.reserve(retained, payload)
        self.assertEqual(
            ("denied", "revoked", None), (result.outcome, result.reason, result.state)
        )
        self.assertTrue(result.reservation is None, "denial returned a reservation")

    def assert_usage_totals(self, gateway: Gateway, *, held: int, spent: int) -> None:
        self.assertEqual(
            {"held_units": held, "spent_units": spent, "limit_units": self.LIMIT},
            gateway.inspect_usage(self.account),
        )
        self.assertEqual(
            {
                "held_units": held,
                "spent_units": spent,
                "limit_units": 1000,
                "paused": False,
            },
            gateway.inspect_global_usage(),
        )

    def test_grant_expiry_after_reservation_releases_without_dispatch(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway, expires_in=30)
        reserved = gateway.reserve(self.credential, self.payload(56))

        self.clock.advance(31)
        refused = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("grant_expired", refused.reason)
        self.assertEqual("released", refused.state)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_reserved_ttl_releases_only_before_dispatch(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(57))

        self.clock.advance(60)
        refused = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("expired", refused.reason)
        self.assertEqual("released", refused.state)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

        replay = gateway.reserve(self.credential, self.payload(57))
        self.assertEqual("duplicate", replay.outcome)
        self.assertEqual("released", replay.state)
        self.assertIsNone(replay.reservation)

    def test_equivalent_duplicate_at_exact_expiry_releases_only_owned_row(
        self,
    ) -> None:
        gateway = self.make_gateway(global_limit=self.PRICE * 2)
        self.seed(gateway, limit=self.PRICE * 2)
        owned = gateway.reserve(self.credential, self.payload(230))
        unrelated = gateway.reserve(self.credential, self.payload(231))
        self.assertEqual("reserved", owned.outcome)
        self.assertEqual("reserved", unrelated.outcome)
        self.assertEqual(
            self.PRICE * 2,
            gateway.inspect_usage(self.account)["held_units"],
        )
        self.assertEqual(self.PRICE * 2, gateway.inspect_global_usage()["held_units"])
        unrelated_before = gateway.inspect_request(self.account, self.rid(231))

        self.clock.advance(60)
        replay = gateway.reserve(self.credential, self.payload(230))
        self.assertEqual("duplicate", replay.outcome)
        self.assertEqual("released", replay.state)
        self.assertIsNone(replay.reservation)
        self.assertEqual(
            "released",
            gateway.inspect_request(self.account, self.rid(230))["state"],
        )
        self.assertEqual(
            unrelated_before,
            gateway.inspect_request(self.account, self.rid(231)),
        )
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(self.PRICE, gateway.inspect_global_usage()["held_units"])

        reopened = self.make_gateway(global_limit=self.PRICE * 2)
        self.assertEqual(
            "released",
            reopened.inspect_request(self.account, self.rid(230))["state"],
        )
        self.assertEqual(
            unrelated_before,
            reopened.inspect_request(self.account, self.rid(231)),
        )
        self.assertEqual(self.PRICE, reopened.inspect_usage(self.account)["held_units"])
        self.assertEqual(
            self.PRICE,
            reopened.inspect_global_usage()["held_units"],
        )
        again = reopened.reserve(self.credential, self.payload(230))
        self.assertEqual(("duplicate", "released"), (again.outcome, again.state))
        self.assertIsNone(again.reservation)
        final = reopened.claim(self.credential, owned.reservation)
        self.assertEqual(("already_final", "released"), (final.outcome, final.state))
        self.assertEqual(0, self.upstream.calls)
        with closing(sqlite3.connect(self.db_path)) as connection:
            rows = connection.execute(
                """
                SELECT request_id, state FROM requests
                WHERE account_id = ?
                ORDER BY id
                """,
                (self.account,),
            ).fetchall()
        self.assertEqual(
            [(self.rid(230), "released"), (self.rid(231), "reserved")],
            [tuple(row) for row in rows],
        )

        self.assertEqual(1, gateway.sweep_expired())
        self.assertEqual(
            "released",
            gateway.inspect_request(self.account, self.rid(231))["state"],
        )
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_conflicting_payload_at_exact_expiry_reports_durable_state_without_sweep(
        self,
    ) -> None:
        gateway = self.make_gateway(global_limit=self.PRICE * 2)
        self.seed(gateway, limit=self.PRICE * 2)
        first = gateway.reserve(self.credential, self.payload(231, text="first"))
        second = gateway.reserve(self.credential, self.payload(232, text="second"))
        self.assertEqual("reserved", first.outcome)
        self.assertEqual("reserved", second.outcome)
        self.assertEqual(
            self.PRICE * 2,
            gateway.inspect_usage(self.account)["held_units"],
        )
        before = {
            number: gateway.inspect_request(self.account, self.rid(number))
            for number in (231, 232)
        }

        self.clock.advance(60)
        conflict = gateway.reserve(
            self.credential,
            self.payload(231, text="changed"),
        )
        self.assertEqual("conflict", conflict.outcome)
        self.assertEqual("request_id_conflict", conflict.reason)
        self.assertEqual("reserved", conflict.state)
        self.assertIsNone(conflict.reservation)
        self.assertEqual(
            before,
            {
                number: gateway.inspect_request(self.account, self.rid(number))
                for number in (231, 232)
            },
        )
        self.assertEqual(
            self.PRICE * 2,
            gateway.inspect_usage(self.account)["held_units"],
        )

        reopened = self.make_gateway(global_limit=self.PRICE * 2)
        self.assertEqual(
            before,
            {
                number: reopened.inspect_request(self.account, self.rid(number))
                for number in (231, 232)
            },
        )
        self.assertEqual(
            self.PRICE * 2,
            reopened.inspect_usage(self.account)["held_units"],
        )
        self.assertEqual(self.PRICE * 2, reopened.inspect_global_usage()["held_units"])
        self.assertEqual(0, self.upstream.calls)

        self.assertEqual(2, gateway.sweep_expired())
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_settled_request_is_not_age_released(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(58))
        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("dispatched", claimed.outcome)

        self.clock.advance(1_000_000)
        self.assertEqual(
            "settled", gateway.inspect_request(self.account, self.rid(58))["state"]
        )
        self.assertEqual(3, gateway.inspect_usage(self.account)["spent_units"])
        again = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("already_final", again.outcome)
        self.assertEqual("settled", again.state)
        self.assertEqual(1, self.upstream.calls)

    def test_unknown_upstream_usage_is_conservative_and_replays(self) -> None:
        upstream = CountingUpstream(usage_units=None)
        gateway = self.make_gateway(upstream=upstream)
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(59))

        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("uncertain", claimed.outcome)
        self.assertEqual("uncertain", claimed.state)
        self.assertEqual(1, upstream.calls)
        self.assertEqual(
            {"held_units": 0, "spent_units": self.PRICE, "limit_units": self.LIMIT},
            gateway.inspect_usage(self.account),
        )

        self.clock.advance(100)
        again = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("already_final", again.outcome)
        self.assertEqual("uncertain", again.state)
        self.assertEqual(1, upstream.calls)

        reopened = self.make_gateway(upstream=upstream)
        replay = reopened.reserve(self.credential, self.payload(59))
        self.assertEqual("duplicate", replay.outcome)
        self.assertEqual("uncertain", replay.state)
        self.assertIsNone(replay.reservation)
        after_reopen = reopened.claim(self.credential, reserved.reservation)
        self.assertEqual("already_final", after_reopen.outcome)
        self.assertEqual(1, upstream.calls)
        self.assertEqual(
            self.PRICE, reopened.inspect_usage(self.account)["spent_units"]
        )

    def test_invalid_upstream_usage_and_errors_are_uncertain(self) -> None:
        upstream = CountingUpstream(usage_units=self.PRICE + 1)
        gateway = self.make_gateway(upstream=upstream)
        self.seed(gateway)

        over = gateway.reserve(self.credential, self.payload(60))
        claimed = gateway.claim(self.credential, over.reservation)
        self.assertEqual("uncertain", claimed.outcome)
        self.assertEqual("uncertain", claimed.state)
        self.assertEqual(1, upstream.calls)

        upstream.error = RuntimeError("synthetic upstream failure")
        failed = gateway.reserve(self.credential, self.payload(61))
        claimed = gateway.claim(self.credential, failed.reservation)
        self.assertEqual("uncertain", claimed.outcome)
        self.assertEqual(2, upstream.calls)

        self.assertEqual(
            {"held_units": 0, "spent_units": self.PRICE * 2, "limit_units": self.LIMIT},
            gateway.inspect_usage(self.account),
        )

    def test_store_failure_during_reserve_rolls_back_without_upstream(self) -> None:
        def fault(stage: str) -> None:
            if stage == "reserve.after_insert":
                raise StoreFailure(stage)

        gateway = self.make_gateway(fault_hook=fault)
        self.seed(gateway)
        failed = gateway.reserve(self.credential, self.payload(62))
        self.assertEqual("denied", failed.outcome)
        self.assertEqual("store_failure", failed.reason)
        self.assertEqual(0, self.upstream.calls)
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(62)))
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(0, gateway.inspect_global_usage()["held_units"])

        retried = self.make_gateway()
        reserved = retried.reserve(self.credential, self.payload(62))
        self.assertEqual("reserved", reserved.outcome)
        self.assertEqual(0, self.upstream.calls)

    def test_failed_new_key_reserve_discards_provisional_expired_sweep(
        self,
    ) -> None:
        armed = False
        stages: list[str] = []

        def fault(stage: str) -> None:
            stages.append(stage)
            if armed and stage == "reserve.after_insert":
                raise StoreFailure(stage)

        gateway = self.make_gateway(fault_hook=fault)
        self.seed(gateway)
        abandoned = gateway.reserve(self.credential, self.payload(82))
        self.assertEqual("reserved", abandoned.outcome)
        swept_row = gateway.inspect_request(self.account, self.rid(82))
        self.assertEqual("reserved", swept_row["state"])
        self.assertEqual(abandoned.reservation.expires_at, swept_row["expires_at"])
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(self.PRICE, gateway.inspect_global_usage()["held_units"])

        # The hold is expired but still counts until some transaction sweeps it.
        self.clock.advance(61)

        armed = True
        failed = gateway.reserve(self.credential, self.payload(83))
        self.assertEqual("denied", failed.outcome)
        self.assertEqual("store_failure", failed.reason)
        self.assertEqual(2, stages.count("reserve.after_insert"))
        self.assertEqual(0, self.upstream.calls)

        reopened = self.make_gateway()
        row = reopened.inspect_request(self.account, self.rid(82))
        self.assertEqual("reserved", row["state"])
        self.assertEqual(swept_row["created_at"], row["created_at"])
        self.assertEqual(swept_row["expires_at"], row["expires_at"])
        self.assertEqual(swept_row["updated_at"], row["updated_at"])
        self.assertEqual(swept_row["dispatched_at"], row["dispatched_at"])
        self.assertEqual(swept_row["settled_units"], row["settled_units"])
        self.assertEqual(
            {"held_units": self.PRICE, "spent_units": 0, "limit_units": self.LIMIT},
            reopened.inspect_usage(self.account),
        )
        self.assertEqual(
            {
                "held_units": self.PRICE,
                "spent_units": 0,
                "limit_units": 1000,
                "paused": False,
            },
            reopened.inspect_global_usage(),
        )
        self.assertIsNone(reopened.inspect_request(self.account, self.rid(83)))
        self.assertEqual(0, self.upstream.calls)

    def test_store_failure_during_claim_never_reaches_upstream(self) -> None:
        def fault(stage: str) -> None:
            if stage == "claim.after_dispatch":
                raise StoreFailure(stage)

        gateway = self.make_gateway(fault_hook=fault)
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(63))
        failed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("denied", failed.outcome)
        self.assertEqual("store_failure", failed.reason)
        self.assertEqual(0, self.upstream.calls)
        row = gateway.inspect_request(self.account, self.rid(63))
        self.assertEqual("reserved", row["state"])
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])

        retried = self.make_gateway()
        claimed = retried.claim(self.credential, reserved.reservation)
        self.assertEqual("dispatched", claimed.outcome)
        self.assertEqual(1, self.upstream.calls)
        self.assertEqual(
            "settled", retried.inspect_request(self.account, self.rid(63))["state"]
        )

    def test_reopened_gateway_never_redispatches_a_settled_request(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(69))
        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("dispatched", claimed.outcome)
        self.assertEqual(1, self.upstream.calls)

        reopened = self.make_gateway()
        replay = reopened.reserve(self.credential, self.payload(69))
        self.assertEqual("duplicate", replay.outcome)
        self.assertEqual("settled", replay.state)
        self.assertIsNone(replay.reservation)
        again = reopened.claim(self.credential, reserved.reservation)
        self.assertEqual("already_final", again.outcome)
        self.assertEqual("settled", again.state)
        self.assertEqual(1, self.upstream.calls)
        self.assertEqual(
            "settled",
            reopened.inspect_request(self.account, self.rid(69))["state"],
        )

    def test_settlement_failure_leaves_dispatched_and_reopen_never_redispatches(
        self,
    ) -> None:
        def fault(stage: str) -> None:
            if stage == "settlement.before_commit":
                raise StoreFailure(stage)

        gateway = self.make_gateway(fault_hook=fault)
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(70))
        failed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("uncertain", failed.outcome)
        self.assertEqual("settlement_failed", failed.reason)
        self.assertEqual("dispatched", failed.state)
        self.assertEqual(1, self.upstream.calls)
        row = gateway.inspect_request(self.account, self.rid(70))
        self.assertEqual("dispatched", row["state"])
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])

        self.clock.advance(1_000_000)
        reopened = self.make_gateway()
        again = reopened.claim(self.credential, reserved.reservation)
        self.assertEqual("already_final", again.outcome)
        self.assertEqual("dispatched", again.state)
        self.assertEqual(1, self.upstream.calls)
        self.assertEqual(
            self.PRICE,
            reopened.inspect_usage(self.account)["held_units"],
        )
        self.assertEqual(0, reopened.inspect_usage(self.account)["spent_units"])

    def test_reserve_samples_clock_after_waiting_for_write_lock(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway, expires_in=10)
        result = self.run_blocked_on_begin(
            gateway,
            lambda: gateway.reserve(self.credential, self.payload(100)),
            advance=11,
        )
        self.assertDenied(result, "grant_expired")
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_claim_samples_clock_after_waiting_for_write_lock(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(101))
        self.assertEqual("reserved", reserved.outcome)
        result = self.run_blocked_on_begin(
            gateway,
            lambda: gateway.claim(self.credential, reserved.reservation),
            advance=60,
        )
        self.assertEqual("denied", result.outcome)
        self.assertEqual("expired", result.reason)
        self.assertEqual("released", result.state)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_expired_credential_with_valid_grant_denied_before_reserve(self) -> None:
        gateway = self.make_gateway()
        gateway.register_credential(
            self.credential,
            self.account,
            expires_at=self.clock.now,
        )
        gateway.grant(
            self.account,
            limit_units=self.LIMIT,
            expires_at=self.clock.now + 1000,
        )
        self.assertDenied(
            gateway.reserve(self.credential, self.payload(102)),
            "credential_expired",
        )

    def test_expired_credential_after_reservation_releases_without_dispatch(
        self,
    ) -> None:
        gateway = self.make_gateway()
        self.seed(gateway, credential_expires_in=30)
        reserved = gateway.reserve(self.credential, self.payload(103))
        self.assertEqual("reserved", reserved.outcome)

        self.clock.advance(31)
        refused = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("credential_expired", refused.reason)
        self.assertEqual("released", refused.state)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

    def test_claim_rechecks_current_price_and_free_only_policy(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        cases = [
            (
                "changed price",
                self.make_gateway(prices={self.MODEL: self.PRICE + 1}),
                "price_changed",
            ),
            ("unknown price", self.make_gateway(prices={}), "unknown_price"),
            (
                "free-only",
                self.make_gateway(
                    allow_positive=False,
                    free_account_limit=10,
                    free_global_limit=10,
                ),
                "price_not_free",
            ),
        ]
        for index, (label, reopened, reason) in enumerate(cases, start=104):
            with self.subTest(label=label):
                reserved = gateway.reserve(self.credential, self.payload(index))
                self.assertEqual("reserved", reserved.outcome)
                refused = reopened.claim(self.credential, reserved.reservation)
                self.assertEqual("denied", refused.outcome)
                self.assertEqual(reason, refused.reason)
                self.assertEqual("released", refused.state)
                self.assertEqual(0, self.upstream.calls)
                self.assertEqual(
                    0,
                    gateway.inspect_usage(self.account)["held_units"],
                )

    def test_claim_rechecks_reduced_account_ceiling_and_releases_only_its_hold(
        self,
    ) -> None:
        gateway = self.make_gateway()
        self.seed(gateway, limit=self.PRICE * 2)
        first = gateway.reserve(self.credential, self.payload(107))
        second = gateway.reserve(self.credential, self.payload(108))
        self.assertEqual("reserved", first.outcome)
        self.assertEqual("reserved", second.outcome)
        self.assertEqual(
            self.PRICE * 2,
            gateway.inspect_usage(self.account)["held_units"],
        )

        gateway.grant(
            self.account,
            limit_units=self.PRICE,
            expires_at=self.clock.now + 1000,
        )
        refused = gateway.claim(self.credential, first.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("account_limit_exceeded", refused.reason)
        self.assertEqual("released", refused.state)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(
            "released",
            gateway.inspect_request(self.account, self.rid(107))["state"],
        )
        self.assertEqual(
            "reserved",
            gateway.inspect_request(self.account, self.rid(108))["state"],
        )
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])

        accepted = gateway.claim(self.credential, second.reservation)
        self.assertEqual("dispatched", accepted.outcome)
        self.assertEqual(1, self.upstream.calls)
        self.assertEqual(3, gateway.inspect_usage(self.account)["spent_units"])

    def test_claim_rechecks_reduced_global_ceiling(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(109))
        self.assertEqual("reserved", reserved.outcome)

        connection = sqlite3.connect(self.db_path, timeout=30)
        try:
            connection.execute(
                "UPDATE global_usage SET limit_units = ? WHERE singleton = 1",
                (self.PRICE - 1,),
            )
            connection.commit()
        finally:
            connection.close()

        refused = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("global_limit_exceeded", refused.reason)
        self.assertEqual("released", refused.state)
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(0, gateway.inspect_global_usage()["held_units"])

    def test_reserve_connect_failure_is_stable_store_failure(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)

        def unavailable():
            raise sqlite3.OperationalError("synthetic store unavailable")

        gateway._connect = unavailable
        result = gateway.reserve(self.credential, self.payload(110))
        self.assertEqual("denied", result.outcome)
        self.assertEqual("store_failure", result.reason)
        self.assertEqual(0, self.upstream.calls)

    def test_claim_connect_failure_is_stable_store_failure(self) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(111))
        original = gateway._connect

        def unavailable():
            raise sqlite3.OperationalError("synthetic store unavailable")

        gateway._connect = unavailable
        refused = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("denied", refused.outcome)
        self.assertEqual("store_failure", refused.reason)
        self.assertEqual(0, self.upstream.calls)

        gateway._connect = original
        self.assertEqual(
            "reserved",
            gateway.inspect_request(self.account, self.rid(111))["state"],
        )
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])

    def test_settlement_connect_failure_keeps_charged_hold_and_returns_uncertain(
        self,
    ) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(112))
        original = gateway._connect
        calls = {"count": 0}

        def flaky():
            calls["count"] += 1
            if calls["count"] == 2:
                raise sqlite3.OperationalError("synthetic settlement store unavailable")
            return original()

        gateway._connect = flaky
        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("uncertain", claimed.outcome)
        self.assertEqual("settlement_failed", claimed.reason)
        self.assertEqual("dispatched", claimed.state)
        self.assertEqual(1, self.upstream.calls)

        gateway._connect = original
        row = gateway.inspect_request(self.account, self.rid(112))
        self.assertEqual("dispatched", row["state"])
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(0, gateway.inspect_usage(self.account)["spent_units"])
        again = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("already_final", again.outcome)
        self.assertEqual("dispatched", again.state)
        self.assertEqual(1, self.upstream.calls)

    def test_integer_configuration_is_bounded_to_sqlite_range(self) -> None:
        too_large = 2**63
        with self.assertRaises(ValueError):
            self.make_gateway(global_limit=too_large)
        with self.assertRaises(ValueError):
            self.make_gateway(prices={self.MODEL: too_large})
        with self.assertRaises(ValueError):
            self.make_gateway(reservation_ttl=too_large)

        gateway = self.make_gateway()
        with self.assertRaises(ValueError):
            gateway.register_credential(
                "cred-range-0000-0001",
                "acct-range-0001",
                expires_at=too_large,
            )
        gateway.register_credential("cred-range-0000-0002", "acct-range-0002")
        with self.assertRaises(ValueError):
            gateway.grant(
                "acct-range-0002",
                limit_units=too_large,
                expires_at=self.clock.now + 1,
            )
        with self.assertRaises(ValueError):
            gateway.grant(
                "acct-range-0002",
                limit_units=1,
                expires_at=too_large,
            )

    def test_global_limit_conflict_on_reopen_is_rejected(self) -> None:
        self.make_gateway(global_limit=1000)
        self.make_gateway(global_limit=1000)
        with self.assertRaises(ValueError):
            self.make_gateway(global_limit=999)

    def test_opportunistic_sweep_releases_abandoned_hold_before_new_request(
        self,
    ) -> None:
        gateway = self.make_gateway(global_limit=self.PRICE)
        self.seed(gateway, limit=self.PRICE)
        abandoned = gateway.reserve(self.credential, self.payload(113))
        self.assertEqual("reserved", abandoned.outcome)
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])

        self.clock.advance(61)
        fresh = gateway.reserve(self.credential, self.payload(114))
        self.assertEqual("reserved", fresh.outcome)
        self.assertEqual(
            "released",
            gateway.inspect_request(self.account, self.rid(113))["state"],
        )
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(0, self.upstream.calls)

    def test_explicit_sweep_releases_abandoned_hold_and_retains_tombstone(
        self,
    ) -> None:
        gateway = self.make_gateway(global_limit=self.PRICE)
        self.seed(gateway, limit=self.PRICE)
        reserved = gateway.reserve(self.credential, self.payload(115))
        self.assertEqual("reserved", reserved.outcome)

        self.clock.advance(61)
        self.assertEqual(1, gateway.sweep_expired())
        self.assertEqual(
            "released",
            gateway.inspect_request(self.account, self.rid(115))["state"],
        )
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

        replay = gateway.reserve(self.credential, self.payload(115))
        self.assertEqual("duplicate", replay.outcome)
        self.assertEqual("released", replay.state)
        self.assertIsNone(replay.reservation)
        fresh = gateway.reserve(self.credential, self.payload(116))
        self.assertEqual("reserved", fresh.outcome)

    def test_sweep_does_not_release_dispatched_or_uncertain_hold(self) -> None:
        def fault(stage: str) -> None:
            if stage == "settlement.before_commit":
                raise StoreFailure(stage)

        upstream = CountingUpstream()
        gateway = self.make_gateway(fault_hook=fault, upstream=upstream)
        self.seed(gateway)
        dispatched = gateway.reserve(self.credential, self.payload(117))
        failed = gateway.claim(self.credential, dispatched.reservation)
        self.assertEqual("uncertain", failed.outcome)
        self.assertEqual("dispatched", failed.state)

        upstream.usage_units = None
        uncertain = gateway.reserve(self.credential, self.payload(118))
        claimed = gateway.claim(self.credential, uncertain.reservation)
        self.assertEqual("uncertain", claimed.outcome)
        self.assertEqual("uncertain", claimed.state)

        self.clock.advance(61)
        self.assertEqual(0, gateway.sweep_expired())
        self.assertEqual(
            "dispatched",
            gateway.inspect_request(self.account, self.rid(117))["state"],
        )
        self.assertEqual(
            "uncertain",
            gateway.inspect_request(self.account, self.rid(118))["state"],
        )
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["spent_units"])
        self.assertEqual(2, upstream.calls)

    def test_claim_rejects_wrong_account_tampered_reservation_and_missing_row(
        self,
    ) -> None:
        gateway = self.make_gateway()
        other_credential = "cred-beta-0000-0001"
        other_account = "acct-beta-0001"
        self.seed(gateway)
        self.seed(gateway, credential=other_credential, account=other_account)
        reserved = gateway.reserve(self.credential, self.payload(119))
        self.assertEqual("reserved", reserved.outcome)
        self.assertIsNotNone(reserved.reservation)
        original = reserved.reservation
        before = gateway.inspect_usage(self.account)
        cases = [
            ("wrong account", other_credential, original, "not_owner"),
            (
                "tampered text",
                self.credential,
                replace(original, text="changed"),
                "not_owner",
            ),
            (
                "tampered model",
                self.credential,
                replace(original, model="synthetic-other"),
                "not_owner",
            ),
            (
                "tampered units",
                self.credential,
                replace(original, units=self.PRICE - 1),
                "not_owner",
            ),
            (
                "tampered token",
                self.credential,
                replace(original, token="0" * 64),
                "not_owner",
            ),
            (
                "missing row",
                self.credential,
                replace(original, request_id=self.rid(999)),
                "no_reservation",
            ),
            ("malformed none", self.credential, None, "invalid_reservation"),
            (
                "malformed object",
                self.credential,
                object(),
                "invalid_reservation",
            ),
        ]
        for label, credential, reservation, reason in cases:
            with self.subTest(label=label):
                refused = gateway.claim(credential, reservation)
                self.assertEqual("denied", refused.outcome)
                self.assertEqual(reason, refused.reason)
                self.assertEqual(0, self.upstream.calls)
                self.assertEqual(before, gateway.inspect_usage(self.account))
                self.assertEqual(
                    "reserved",
                    gateway.inspect_request(self.account, self.rid(119))["state"],
                )

    def test_reconcile_uncertain_settles_once_and_rejects_invalid_or_duplicate(
        self,
    ) -> None:
        upstream = CountingUpstream(usage_units=None)
        gateway = self.make_gateway(upstream=upstream)
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(120))
        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("uncertain", claimed.outcome)
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["spent_units"])

        too_large = gateway.reconcile_uncertain(
            self.account,
            self.rid(120),
            self.PRICE + 1,
        )
        self.assertEqual("rejected", too_large.outcome)
        self.assertEqual("invalid_amount", too_large.reason)
        negative = gateway.reconcile_uncertain(self.account, self.rid(120), -1)
        self.assertEqual("rejected", negative.outcome)
        self.assertEqual("invalid_amount", negative.reason)
        wrong_account = gateway.reconcile_uncertain("acct-other-0001", self.rid(120), 1)
        self.assertEqual("rejected", wrong_account.outcome)
        self.assertEqual("not_found", wrong_account.reason)
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["spent_units"])

        reconciled = gateway.reconcile_uncertain(self.account, self.rid(120), 2)
        self.assertEqual("reconciled", reconciled.outcome)
        self.assertEqual("settled", reconciled.state)
        self.assertEqual(2, reconciled.settled_units)
        self.assertEqual(2, gateway.inspect_usage(self.account)["spent_units"])
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

        duplicate = gateway.reconcile_uncertain(self.account, self.rid(120), 0)
        self.assertEqual("rejected", duplicate.outcome)
        self.assertEqual("not_uncertain", duplicate.reason)
        self.assertEqual(2, gateway.inspect_usage(self.account)["spent_units"])
        self.assertEqual(1, upstream.calls)

    def test_reconcile_uncertain_rejects_wrong_state_and_missing_row_without_refund(
        self,
    ) -> None:
        gateway = self.make_gateway()
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(121))
        pending = gateway.reconcile_uncertain(self.account, self.rid(121), 0)
        self.assertEqual("rejected", pending.outcome)
        self.assertEqual("not_uncertain", pending.reason)
        self.assertEqual(
            "reserved",
            gateway.inspect_request(self.account, self.rid(121))["state"],
        )
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(0, gateway.inspect_usage(self.account)["spent_units"])

        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("dispatched", claimed.outcome)
        settled = gateway.reconcile_uncertain(self.account, self.rid(121), 0)
        self.assertEqual("rejected", settled.outcome)
        self.assertEqual("not_uncertain", settled.reason)
        self.assertEqual(3, gateway.inspect_usage(self.account)["spent_units"])

        missing = gateway.reconcile_uncertain(self.account, self.rid(999), 0)
        self.assertEqual("rejected", missing.outcome)
        self.assertEqual("not_found", missing.reason)
        invalid_account = gateway.reconcile_uncertain("bad account", self.rid(121), 0)
        self.assertEqual("rejected", invalid_account.outcome)
        self.assertEqual("invalid_request", invalid_account.reason)
        invalid_request = gateway.reconcile_uncertain(
            self.account,
            "not-a-uuid",
            0,
        )
        self.assertEqual("rejected", invalid_request.outcome)
        self.assertEqual("invalid_request", invalid_request.reason)

    def test_reconcile_uncertain_store_failure_keeps_conservative_count(self) -> None:
        upstream = CountingUpstream(usage_units=None)

        def fault(stage: str) -> None:
            if stage == "reconciliation.before_commit":
                raise StoreFailure(stage)

        gateway = self.make_gateway(upstream=upstream, fault_hook=fault)
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(122))
        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("uncertain", claimed.outcome)

        failed = gateway.reconcile_uncertain(self.account, self.rid(122), 2)
        self.assertEqual("rejected", failed.outcome)
        self.assertEqual("store_failure", failed.reason)
        self.assertEqual(
            "uncertain",
            gateway.inspect_request(self.account, self.rid(122))["state"],
        )
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["spent_units"])

        recovered = self.make_gateway(upstream=upstream)
        reconciled = recovered.reconcile_uncertain(self.account, self.rid(122), 2)
        self.assertEqual("reconciled", reconciled.outcome)
        self.assertEqual(2, recovered.inspect_usage(self.account)["spent_units"])
        self.assertEqual(1, upstream.calls)

    def test_uncertainty_store_failure_keeps_dispatched_hold_and_returns_uncertain(
        self,
    ) -> None:
        upstream = CountingUpstream()
        upstream.error = RuntimeError("synthetic upstream failure")

        def fault(stage: str) -> None:
            if stage == "uncertainty.before_commit":
                raise StoreFailure(stage)

        gateway = self.make_gateway(upstream=upstream, fault_hook=fault)
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(123))
        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("uncertain", claimed.outcome)
        self.assertEqual("upstream_error", claimed.reason)
        self.assertEqual("dispatched", claimed.state)
        self.assertEqual(1, upstream.calls)

        row = gateway.inspect_request(self.account, self.rid(123))
        self.assertEqual("dispatched", row["state"])
        self.assertEqual(self.PRICE, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(0, gateway.inspect_usage(self.account)["spent_units"])
        again = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("already_final", again.outcome)
        self.assertEqual("dispatched", again.state)
        self.assertEqual(1, upstream.calls)

    def test_settlement_timestamp_is_sampled_under_settlement_lock(self) -> None:
        start = self.clock.now
        upstream = CountingUpstream()
        upstream.on_call = lambda: self.clock.advance(50)
        gateway = self.make_gateway(upstream=upstream)
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(124))
        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual("dispatched", claimed.outcome)

        row = gateway.inspect_request(self.account, self.rid(124))
        self.assertEqual(start, row["created_at"])
        self.assertEqual(start, row["dispatched_at"])
        self.assertEqual(start + 50, row["updated_at"])

    def test_prompt_credential_and_dispatch_token_are_absent_from_store_and_logs(
        self,
    ) -> None:
        stream = io.StringIO()
        handler = logging.StreamHandler(stream)
        root = logging.getLogger()
        previous_level = root.level
        root.addHandler(handler)
        root.setLevel(logging.DEBUG)
        prompt_canary = "SYNTHETIC-PROMPT-a9f3"
        try:
            gateway = self.make_gateway()
            self.seed(gateway)
            reserved = gateway.reserve(
                self.credential,
                self.payload(64, text=prompt_canary),
            )
            self.assertEqual("reserved", reserved.outcome)
            claimed = gateway.claim(self.credential, reserved.reservation)
            self.assertEqual("dispatched", claimed.outcome)
        finally:
            root.removeHandler(handler)
            root.setLevel(previous_level)

        token = reserved.reservation.token
        self.assertNotIn(prompt_canary, repr(reserved))
        self.assertNotIn(self.credential, repr(reserved))
        self.assertNotIn(token, repr(reserved))

        blobs = b"\0".join(
            path.read_bytes() for path in self.root.glob("gateway.sqlite3*")
        )
        self.assertNotIn(prompt_canary.encode(), blobs)
        self.assertNotIn(self.credential.encode(), blobs)
        self.assertNotIn(token.encode(), blobs)

        logs = stream.getvalue()
        self.assertNotIn(prompt_canary, logs)
        self.assertNotIn(self.credential, logs)
        self.assertNotIn(token, logs)

    def test_free_only_policy_allows_zero_and_denies_positive_or_unknown(self) -> None:
        upstream = CountingUpstream(usage_units=0)
        gateway = self.make_gateway(
            prices={"synthetic-free-1": 0, "synthetic-paid-1": 3},
            allow_positive=False,
            free_account_limit=10,
            free_global_limit=10,
            upstream=upstream,
        )
        self.seed(gateway)

        free = gateway.reserve(
            self.credential,
            self.payload(65, model="synthetic-free-1"),
        )
        self.assertEqual("reserved", free.outcome)
        paid = gateway.reserve(
            self.credential,
            self.payload(66, model="synthetic-paid-1"),
        )
        self.assertDenied(paid, "price_not_free", upstream=upstream)
        unknown = gateway.reserve(
            self.credential,
            self.payload(67, model="synthetic-unknown-1"),
        )
        self.assertDenied(unknown, "unknown_price", upstream=upstream)

        claimed = gateway.claim(self.credential, free.reservation)
        self.assertEqual("dispatched", claimed.outcome)
        self.assertEqual("settled", claimed.state)
        self.assertEqual(0, claimed.usage_units)
        self.assertEqual(1, upstream.calls)
        self.assertEqual(0, gateway.inspect_usage(self.account)["spent_units"])

    def test_free_only_requires_explicit_bounded_request_limits(self) -> None:
        zero_prices = {self.MODEL: 0}
        missing: list[tuple[str, dict[str, Any]]] = [
            ("missing both", {}),
            ("missing global", {"free_account_limit": 2}),
            ("missing account", {"free_global_limit": 2}),
            ("account zero", {"free_account_limit": 0, "free_global_limit": 2}),
            ("global negative", {"free_account_limit": 2, "free_global_limit": -1}),
            ("account bool", {"free_account_limit": True, "free_global_limit": 2}),
            ("global bool", {"free_account_limit": 2, "free_global_limit": False}),
            ("account float", {"free_account_limit": 2.0, "free_global_limit": 2}),
            ("global string", {"free_account_limit": 2, "free_global_limit": "2"}),
            (
                "account too large",
                {"free_account_limit": 2**63, "free_global_limit": 2},
            ),
            ("global too large", {"free_account_limit": 2, "free_global_limit": 2**63}),
        ]
        for label, limits in missing:
            with self.subTest(label=label):
                with self.assertRaises(ValueError):
                    self.make_gateway(
                        prices=zero_prices,
                        allow_positive=False,
                        **limits,
                    )

        paid_limits: list[tuple[str, dict[str, Any]]] = [
            ("paid account", {"free_account_limit": 2}),
            ("paid global", {"free_global_limit": 2}),
            ("paid both", {"free_account_limit": 2, "free_global_limit": 2}),
        ]
        for label, limits in paid_limits:
            with self.subTest(label=label):
                with self.assertRaises(ValueError):
                    self.make_gateway(**limits)

        self.assertIsNotNone(self.make_free_gateway())

    def test_free_request_limits_refuse_exact_sqlite_maximum_per_field(self) -> None:
        exact_maximum = 2**63 - 1
        cases = (
            ("free_account_limit", "free_account_request_limit", "free_global_limit"),
            ("free_global_limit", "free_global_request_limit", "free_account_limit"),
        )
        for field_name, message, other_name in cases:
            limits: dict[str, Any] = {field_name: exact_maximum, other_name: 2}
            with self.subTest(field=field_name):
                with self.assertRaisesRegex(ValueError, message):
                    self.make_gateway(
                        prices={self.MODEL: 0},
                        allow_positive=False,
                        **limits,
                    )

    def test_free_request_limits_both_at_maximum_still_reserve(self) -> None:
        maximum = 2**63 - 2
        gateway = self.make_free_gateway(
            account_limit=maximum,
            request_limit=maximum,
        )
        self.seed(gateway)

        admitted = gateway.reserve(self.credential, self.payload(73))
        self.assertEqual(
            ("reserved", None, "reserved"),
            (admitted.outcome, admitted.reason, admitted.state),
        )
        self.assertIsNotNone(admitted.reservation)
        self.assertEqual(
            "reserved",
            gateway.reserve(self.credential, self.payload(74)).outcome,
        )
        with closing(sqlite3.connect(self.db_path)) as connection:
            count = connection.execute(
                "SELECT COUNT(*) FROM requests WHERE state <> 'released'"
            ).fetchone()[0]
        self.assertEqual(2, count)
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])
        self.assertEqual(0, self.upstream.calls)

    def test_free_account_request_limit_denies_without_row_or_call(self) -> None:
        gateway = self.make_free_gateway(account_limit=2, request_limit=10)
        self.seed(gateway)
        for number in (200, 201):
            admitted = gateway.reserve(self.credential, self.payload(number))
            self.assertEqual("reserved", admitted.outcome)
            self.assertIsNotNone(admitted.reservation)

        denied = gateway.reserve(self.credential, self.payload(202))
        self.assertEqual(
            ("denied", "request_limit_exceeded", None),
            (denied.outcome, denied.reason, denied.state),
        )
        self.assertIsNone(denied.reservation)
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(202)))
        self.assertEqual(0, self.upstream.calls)
        self.assertEqual(0, gateway.inspect_usage(self.account)["held_units"])

        replay = gateway.reserve(self.credential, self.payload(200))
        self.assertEqual(("duplicate", "reserved"), (replay.outcome, replay.state))
        self.assertIsNone(replay.reservation)

    def test_free_duplicate_and_conflict_at_ceiling_admit_no_new_row(self) -> None:
        gateway = self.make_free_gateway(
            account_limit=1,
            request_limit=1,
            upstream=CountingUpstream(usage_units=0),
        )
        self.seed(gateway)
        first = gateway.reserve(self.credential, self.payload(203))
        self.assertEqual("reserved", first.outcome)

        duplicate = gateway.reserve(self.credential, self.payload(203))
        self.assertEqual(
            ("duplicate", "reserved"), (duplicate.outcome, duplicate.state)
        )
        conflict = gateway.reserve(
            self.credential,
            self.payload(203, text="changed synthetic text"),
        )
        self.assertEqual(
            ("conflict", "request_id_conflict"),
            (conflict.outcome, conflict.reason),
        )
        self.assertIsNone(conflict.reservation)

        denied = gateway.reserve(self.credential, self.payload(204))
        self.assertEqual("request_limit_exceeded", denied.reason)
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(204)))
        self.assertEqual(0, self.upstream.calls)

        claimed = gateway.claim(self.credential, first.reservation)
        self.assertEqual(
            ("dispatched", "settled", 0),
            (claimed.outcome, claimed.state, claimed.usage_units),
        )
        settled_duplicate = gateway.reserve(self.credential, self.payload(203))
        self.assertEqual(
            ("duplicate", "settled"),
            (settled_duplicate.outcome, settled_duplicate.state),
        )
        still_denied = gateway.reserve(self.credential, self.payload(205))
        self.assertEqual("request_limit_exceeded", still_denied.reason)
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(205)))

    def test_free_account_ceiling_is_isolated_per_account(self) -> None:
        gateway = self.make_free_gateway(account_limit=1, request_limit=10)
        other_credential = "cred-beta-0000-0001"
        other_account = "acct-beta-0001"
        self.seed(gateway)
        self.seed(
            gateway,
            credential=other_credential,
            account=other_account,
        )

        left = gateway.reserve(self.credential, self.payload(206))
        self.assertEqual("reserved", left.outcome)
        left_denied = gateway.reserve(self.credential, self.payload(207))
        self.assertEqual(
            ("denied", "request_limit_exceeded"),
            (left_denied.outcome, left_denied.reason),
        )
        right = gateway.reserve(other_credential, self.payload(208))
        self.assertEqual("reserved", right.outcome)
        self.assertEqual(0, self.upstream.calls)

    def test_free_global_ceiling_spans_accounts_with_one_refusal_reason(self) -> None:
        gateway = self.make_free_gateway(account_limit=5, request_limit=2)
        other_credential = "cred-beta-0000-0002"
        other_account = "acct-beta-0002"
        self.seed(gateway)
        self.seed(
            gateway,
            credential=other_credential,
            account=other_account,
        )

        left = gateway.reserve(self.credential, self.payload(209))
        right = gateway.reserve(other_credential, self.payload(210))
        self.assertEqual("reserved", left.outcome)
        self.assertEqual("reserved", right.outcome)

        denied = gateway.reserve(self.credential, self.payload(211))
        self.assertEqual(
            ("denied", "request_limit_exceeded", None),
            (denied.outcome, denied.reason, denied.state),
        )
        self.assertIsNone(denied.reservation)
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(211)))
        self.assertIsNone(gateway.inspect_request(other_account, self.rid(211)))
        self.assertEqual(0, self.upstream.calls)

    def test_free_request_ceiling_persists_across_reopen_and_release_frees_slot(
        self,
    ) -> None:
        gateway = self.make_free_gateway(
            account_limit=2,
            request_limit=2,
            upstream=CountingUpstream(usage_units=0),
        )
        self.seed(gateway)
        first = gateway.reserve(self.credential, self.payload(212))
        second = gateway.reserve(self.credential, self.payload(213))
        self.assertEqual("reserved", first.outcome)
        self.assertEqual("reserved", second.outcome)

        reopened = self.make_free_gateway(
            account_limit=2,
            request_limit=2,
            upstream=CountingUpstream(usage_units=0),
        )
        denied = reopened.reserve(self.credential, self.payload(214))
        self.assertEqual("request_limit_exceeded", denied.reason)
        self.assertIsNone(reopened.inspect_request(self.account, self.rid(214)))

        claimed = reopened.claim(self.credential, second.reservation)
        self.assertEqual(
            ("dispatched", "settled", 0),
            (claimed.outcome, claimed.state, claimed.usage_units),
        )
        replay = reopened.reserve(self.credential, self.payload(213))
        self.assertEqual(("duplicate", "settled"), (replay.outcome, replay.state))

        self.clock.advance(61)
        self.assertEqual(1, reopened.sweep_expired())
        self.assertEqual(
            "released",
            reopened.inspect_request(self.account, self.rid(212))["state"],
        )
        fresh = reopened.reserve(self.credential, self.payload(215))
        self.assertEqual("reserved", fresh.outcome)
        denied_again = reopened.reserve(self.credential, self.payload(216))
        self.assertEqual("request_limit_exceeded", denied_again.reason)
        self.assertIsNone(reopened.inspect_request(self.account, self.rid(216)))

    def test_free_released_row_frees_one_slot_but_settled_does_not(
        self,
    ) -> None:
        gateway = self.make_free_gateway(
            account_limit=2,
            request_limit=2,
            upstream=CountingUpstream(usage_units=0),
        )
        self.seed(gateway)
        abandoned = gateway.reserve(self.credential, self.payload(215))
        settled = gateway.reserve(self.credential, self.payload(216))
        self.assertEqual("reserved", abandoned.outcome)
        self.assertEqual("reserved", settled.outcome)

        claimed = gateway.claim(self.credential, settled.reservation)
        self.assertEqual(
            ("dispatched", "settled", 0),
            (claimed.outcome, claimed.state, claimed.usage_units),
        )
        denied = gateway.reserve(self.credential, self.payload(217))
        self.assertEqual("request_limit_exceeded", denied.reason)

        self.clock.advance(61)
        self.assertEqual(1, gateway.sweep_expired())
        self.assertEqual(
            "released",
            gateway.inspect_request(self.account, self.rid(215))["state"],
        )
        fresh = gateway.reserve(self.credential, self.payload(218))
        self.assertEqual("reserved", fresh.outcome)
        denied_again = gateway.reserve(self.credential, self.payload(219))
        self.assertEqual("request_limit_exceeded", denied_again.reason)
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(219)))
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(217)))

    def test_free_uncertain_and_zero_reconciliation_consume_slots(self) -> None:
        upstream = CountingUpstream(usage_units=None)
        gateway = self.make_free_gateway(
            account_limit=1,
            request_limit=1,
            upstream=upstream,
        )
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(220))
        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual(("uncertain", "uncertain"), (claimed.outcome, claimed.state))
        denied = gateway.reserve(self.credential, self.payload(221))
        self.assertEqual("request_limit_exceeded", denied.reason)

        reconciled = gateway.reconcile_uncertain(self.account, self.rid(220), 0)
        self.assertEqual(
            ("reconciled", "settled", 0),
            (reconciled.outcome, reconciled.state, reconciled.settled_units),
        )
        denied_again = gateway.reserve(self.credential, self.payload(222))
        self.assertEqual("request_limit_exceeded", denied_again.reason)
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(221)))
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(222)))
        self.assertEqual(1, upstream.calls)

    def test_free_dispatched_hold_consumes_a_slot(self) -> None:
        def fault(stage: str) -> None:
            if stage == "settlement.before_commit":
                raise StoreFailure(stage)

        gateway = self.make_free_gateway(
            account_limit=1,
            request_limit=1,
            upstream=CountingUpstream(usage_units=0),
            fault_hook=fault,
        )
        self.seed(gateway)
        reserved = gateway.reserve(self.credential, self.payload(223))
        claimed = gateway.claim(self.credential, reserved.reservation)
        self.assertEqual(("uncertain", "dispatched"), (claimed.outcome, claimed.state))
        denied = gateway.reserve(self.credential, self.payload(224))
        self.assertEqual("request_limit_exceeded", denied.reason)
        self.assertIsNone(gateway.inspect_request(self.account, self.rid(224)))

    def test_concurrent_distinct_free_reserves_serialize_at_request_ceiling(
        self,
    ) -> None:
        gateway = self.make_free_gateway(account_limit=2, request_limit=2)
        self.seed(gateway)
        numbers = (225, 226, 227, 228)
        results = self.race(
            *(
                lambda number=number: gateway.reserve(
                    self.credential, self.payload(number)
                )
                for number in numbers
            )
        )
        admitted = [result for result in results if result.outcome == "reserved"]
        denied = [result for result in results if result.outcome == "denied"]
        self.assertEqual(2, len(admitted))
        self.assertEqual(
            [], [result for result in results if result.outcome == "duplicate"]
        )
        self.assertEqual(2, len(denied))
        for result in denied:
            self.assertEqual("request_limit_exceeded", result.reason)
            self.assertIsNone(result.reservation)
        self.assertEqual(0, self.upstream.calls)
        with closing(sqlite3.connect(self.db_path)) as connection:
            count = connection.execute(
                "SELECT COUNT(*) FROM requests WHERE state <> 'released'"
            ).fetchone()[0]
        self.assertEqual(2, count)
        admitted_numbers = {result.reservation.request_id for result in admitted}
        for number in numbers:
            row = gateway.inspect_request(self.account, self.rid(number))
            if self.rid(number) in admitted_numbers:
                self.assertEqual("reserved", row["state"])
            else:
                self.assertIsNone(row)

    def test_reservation_repr_does_not_echo_prompt_or_token(self) -> None:
        reservation = Reservation(
            account_id=self.account,
            request_id=self.rid(68),
            model=self.MODEL,
            text="hidden prompt",
            units=self.PRICE,
            token="hidden-token",
            expires_at=self.clock.now + 60,
        )
        rendered = repr(reservation)
        self.assertNotIn("hidden prompt", rendered)
        self.assertNotIn("hidden-token", rendered)


if __name__ == "__main__":
    unittest.main()
