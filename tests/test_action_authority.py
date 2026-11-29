"""Focused tests for the test-only fake-reply approval/claim fixture.

Only synthetic metadata and a counting in-memory sink are involved. The
fixture actor is an injected trusted test identity, not an authentication
mechanism, and nothing here dispatches a tool, command, or network call.
"""

from __future__ import annotations

import sqlite3
import threading
from concurrent.futures import ThreadPoolExecutor
from dataclasses import FrozenInstanceError
from datetime import datetime, timedelta, timezone

import pytest

from tests.action_authority_fixture import (
    FakeAuthority,
    FakeAuthorityError,
    reply_digest,
)

TENANT = "tenant-a"
ACTOR = "owner-a"
TARGET_ID = "target-01"
TEXT = "hello from the fake reply"
TTL = 300


class Clock:
    def __init__(self) -> None:
        self.now = datetime(2026, 1, 1, 12, 0, 0, tzinfo=timezone.utc)

    def __call__(self) -> datetime:
        return self.now

    def advance(self, seconds: float) -> None:
        self.now += timedelta(seconds=seconds)


class CountingSink:
    """The only effect: record the exact frozen text that reached the adapter."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.sent: list[str] = []

    def send(self, text: str) -> str:
        with self._lock:
            self.sent.append(text)
            return f"fake-ack-{len(self.sent)}"

    @property
    def count(self) -> int:
        with self._lock:
            return len(self.sent)


class DispatchAdapter:
    """Test-only adapter: claim the actual payload, then send exactly that text."""

    def __init__(self, authority: FakeAuthority, sink: CountingSink):
        self.authority = authority
        self.sink = sink

    def send(self, request_id: str, text: str):
        claim = self.authority.claim(request_id, text=text)
        self.sink.send(claim.text)
        return claim


@pytest.fixture
def clock() -> Clock:
    return Clock()


@pytest.fixture
def authority(tmp_path, clock) -> FakeAuthority:
    instance = FakeAuthority(tmp_path / "fake-authority.sqlite3", now_fn=clock)
    try:
        yield instance
    finally:
        instance.close()


def check_error(code: str, call) -> None:
    with pytest.raises(FakeAuthorityError) as info:
        call()
    assert info.value.code == code
    assert str(info.value) == code


def register(
    authority: FakeAuthority,
    *,
    text: str = TEXT,
    tenant: str = TENANT,
    actor: str = ACTOR,
    target_id: str = TARGET_ID,
    enabled: bool = True,
):
    target = authority.register_target(
        tenant=tenant, target_id=target_id, text=text
    )
    grant = authority.grant(
        tenant=tenant, actor=actor, target_id=target_id, enabled=enabled
    )
    return target, grant


def request(
    authority: FakeAuthority,
    *,
    tenant: str = TENANT,
    actor: str = ACTOR,
    target_id: str = TARGET_ID,
):
    return authority.request(tenant=tenant, actor=actor, target_id=target_id)


def approve(authority: FakeAuthority, approval, *, actor: str = ACTOR):
    return authority.decide(
        approval.request_id,
        actor=actor,
        allow=True,
        expected_digest=approval.binding.digest,
        expected_expires_at=approval.expires_at,
    )


def approved(
    authority: FakeAuthority,
    *,
    text: str = TEXT,
    tenant: str = TENANT,
    actor: str = ACTOR,
    target_id: str = TARGET_ID,
):
    target, grant = register(
        authority,
        text=text,
        tenant=tenant,
        actor=actor,
        target_id=target_id,
    )
    approval = request(
        authority, tenant=tenant, actor=actor, target_id=target_id
    )
    return target, grant, approve(authority, approval, actor=actor)


# ---------------------------------------------------------------------------
# Exact payload and binding
# ---------------------------------------------------------------------------


def test_reply_digest_is_exact_bounded_and_unicode_safe() -> None:
    assert reply_digest(TEXT) == reply_digest(TEXT)
    assert reply_digest(TEXT) != reply_digest(TEXT + " ")
    assert reply_digest("é") != reply_digest("e\u0301")
    assert reply_digest("🙂") == reply_digest("🙂")

    for bad in (1, True, None, "", "x" * 1025, "a\x00b", "\ud800"):
        check_error("payload", lambda bad=bad: reply_digest(bad))


def test_binding_is_immutable_typed_and_revision_bound(authority) -> None:
    _, _, approval = approved(authority)
    binding = approval.binding

    assert binding.tenant == TENANT
    assert binding.actor == ACTOR
    assert binding.target_id == TARGET_ID
    assert binding.target_version == 1
    assert binding.action_revision == 1
    assert binding.grant_revision == 1
    assert binding.payload_digest == reply_digest(TEXT)
    assert approval.binding.digest.startswith("sha256:")
    assert approval.status == "approved"

    with pytest.raises(FrozenInstanceError):
        setattr(binding, "tenant", "tenant-b")


def test_target_and_action_revision_are_monotonic(authority) -> None:
    target, _ = register(authority)
    assert (target.version, target.action_revision) == (1, 1)

    same_text = authority.update_target(
        tenant=TENANT, target_id=TARGET_ID, text=TEXT
    )
    assert (same_text.version, same_text.action_revision) == (2, 2)
    assert same_text.payload_digest == target.payload_digest

    changed = authority.update_target(
        tenant=TENANT, target_id=TARGET_ID, text="different"
    )
    assert (changed.version, changed.action_revision) == (3, 3)
    assert changed.payload_digest != target.payload_digest


# ---------------------------------------------------------------------------
# Decision boundaries
# ---------------------------------------------------------------------------


def test_decision_requires_bound_actor_and_exact_display(authority) -> None:
    register(authority)
    approval = request(authority)

    check_error(
        "decision_conflict",
        lambda: authority.decide(
            approval.request_id,
            actor="intruder",
            allow=True,
            expected_digest=approval.binding.digest,
            expected_expires_at=approval.expires_at,
        ),
    )
    check_error(
        "decision_conflict",
        lambda: authority.decide(
            approval.request_id,
            actor=ACTOR,
            allow=True,
            expected_digest=reply_digest("not the displayed payload"),
            expected_expires_at=approval.expires_at,
        ),
    )
    check_error(
        "decision_conflict",
        lambda: authority.decide(
            approval.request_id,
            actor=ACTOR,
            allow=True,
            expected_digest=approval.binding.digest,
            expected_expires_at="2026-01-01T00:00:00+00:00",
        ),
    )

    assert authority.get_request(approval.request_id).status == "pending"
    assert approve(authority, approval).status == "approved"


def test_denied_request_cannot_be_claimed(authority) -> None:
    register(authority)
    approval = request(authority)
    denied = authority.decide(
        approval.request_id,
        actor=ACTOR,
        allow=False,
        expected_digest=approval.binding.digest,
        expected_expires_at=approval.expires_at,
    )
    assert denied.status == "denied"

    check_error(
        "denied", lambda: authority.claim(approval.request_id, text=TEXT)
    )
    assert authority.get_claim(approval.request_id) is None


def test_pending_request_cannot_be_claimed(authority) -> None:
    register(authority)
    approval = request(authority)

    check_error(
        "not_approved", lambda: authority.claim(approval.request_id, text=TEXT)
    )
    assert authority.get_claim(approval.request_id) is None


def test_expiry_blocks_decision_and_claim(authority, clock) -> None:
    register(authority)
    pending = request(authority)
    clock.advance(TTL + 1)

    check_error("expired", lambda: approve(authority, pending))
    assert authority.get_request(pending.request_id).status == "expired"

    _, _, approved_request = approved(authority, target_id="target-02")
    clock.advance(TTL + 1)
    check_error("expired", lambda: approve(authority, approved_request))
    assert authority.get_request(approved_request.request_id).status == "expired"
    check_error(
        "expired",
        lambda: authority.claim(approved_request.request_id, text=TEXT),
    )
    assert authority.get_claim(approved_request.request_id) is None


def test_request_requires_an_enabled_grant(authority) -> None:
    authority.register_target(tenant=TENANT, target_id=TARGET_ID, text=TEXT)

    check_error("unavailable", lambda: request(authority))

    authority.grant(
        tenant=TENANT, actor=ACTOR, target_id=TARGET_ID, enabled=False
    )
    check_error("unavailable", lambda: request(authority))


# ---------------------------------------------------------------------------
# Stale edits, revokes, and actual-payload mismatch
# ---------------------------------------------------------------------------


def test_stale_target_edit_requires_a_new_approval(authority) -> None:
    _, _, approval = approved(authority)
    authority.update_target(
        tenant=TENANT, target_id=TARGET_ID, text="different text"
    )
    sink = CountingSink()
    adapter = DispatchAdapter(authority, sink)

    check_error(
        "mismatch", lambda: adapter.send(approval.request_id, TEXT)
    )
    check_error(
        "mismatch", lambda: adapter.send(approval.request_id, "different text")
    )
    assert sink.count == 0
    assert authority.get_claim(approval.request_id) is None

    fresh = request(authority)
    assert fresh.binding.target_version == 2
    approve(authority, fresh)
    claim = adapter.send(fresh.request_id, "different text")
    assert claim.text == "different text"
    assert sink.sent == ["different text"]


def test_stale_edit_before_decision_cannot_be_approved(authority) -> None:
    register(authority)
    approval = request(authority)
    authority.update_target(
        tenant=TENANT, target_id=TARGET_ID, text="changed before decision"
    )

    check_error("mismatch", lambda: approve(authority, approval))
    assert authority.get_request(approval.request_id).status == "pending"


def test_grant_revoke_after_approval_fails_closed(authority) -> None:
    _, _, approval = approved(authority)
    authority.grant(
        tenant=TENANT, actor=ACTOR, target_id=TARGET_ID, enabled=False
    )

    check_error(
        "unavailable", lambda: authority.claim(approval.request_id, text=TEXT)
    )

    authority.grant(
        tenant=TENANT, actor=ACTOR, target_id=TARGET_ID, enabled=True
    )
    check_error(
        "mismatch", lambda: authority.claim(approval.request_id, text=TEXT)
    )
    assert authority.get_claim(approval.request_id) is None

    fresh = request(authority)
    assert fresh.binding.grant_revision == 3
    approve(authority, fresh)
    sink = CountingSink()
    DispatchAdapter(authority, sink).send(fresh.request_id, TEXT)
    assert sink.sent == [TEXT]


def test_grant_revision_bump_invalidates_old_approval(authority) -> None:
    _, _, approval = approved(authority)
    authority.grant(
        tenant=TENANT, actor=ACTOR, target_id=TARGET_ID, enabled=True
    )

    check_error(
        "mismatch", lambda: authority.claim(approval.request_id, text=TEXT)
    )
    assert authority.get_claim(approval.request_id) is None


def test_claim_payload_mismatch_sends_nothing_and_keeps_approval(authority) -> None:
    _, _, approval = approved(authority)
    sink = CountingSink()
    adapter = DispatchAdapter(authority, sink)

    check_error(
        "mismatch", lambda: adapter.send(approval.request_id, "text B")
    )
    assert sink.count == 0
    assert authority.get_claim(approval.request_id) is None
    assert authority.get_request(approval.request_id).status == "approved"

    claim = adapter.send(approval.request_id, TEXT)
    assert claim.text == TEXT
    assert claim.binding.payload_digest == reply_digest(TEXT)
    assert sink.sent == [TEXT]


# ---------------------------------------------------------------------------
# One-shot claim, receipt, reopen, and lost ACK
# ---------------------------------------------------------------------------


def test_claim_is_single_use_and_delivered_requires_a_receipt(authority) -> None:
    _, _, approval = approved(authority)
    sink = CountingSink()
    adapter = DispatchAdapter(authority, sink)
    claim = adapter.send(approval.request_id, TEXT)

    assert sink.count == 1
    assert claim.settlement == "unsettled"
    assert claim.receipt is None
    assert claim.uncertain is True
    check_error(
        "already_claimed",
        lambda: authority.claim(approval.request_id, text=TEXT),
    )

    check_error(
        "receipt",
        lambda: authority.record_delivered(claim.claim_id, ""),
    )
    assert authority.get_claim(approval.request_id).uncertain is True  # type: ignore[union-attr]

    delivered = authority.record_delivered(claim.claim_id, "fake-ack-1")
    assert delivered.settlement == "delivered"
    assert delivered.receipt == "fake-ack-1"
    assert delivered.uncertain is False
    assert (
        authority.record_delivered(claim.claim_id, "fake-ack-1").settlement
        == "delivered"
    )
    check_error(
        "settlement_conflict",
        lambda: authority.record_delivered(claim.claim_id, "different-ack"),
    )
    assert sink.count == 1


def test_one_target_revision_allows_only_one_fake_send(authority) -> None:
    _, _, first = approved(authority)
    second = request(authority)
    approve(authority, second)
    sink = CountingSink()
    adapter = DispatchAdapter(authority, sink)

    first_claim = adapter.send(first.request_id, TEXT)
    assert sink.sent == [TEXT]

    check_error(
        "already_dispatched",
        lambda: adapter.send(second.request_id, TEXT),
    )
    assert sink.count == 1
    assert authority.get_request(second.request_id).status == "approved"
    assert authority.get_claim(second.request_id) is None
    assert authority.get_claim(first.request_id).claim_id == first_claim.claim_id  # type: ignore[union-attr]


def test_lost_ack_reopen_and_fresh_sibling_cannot_repeat_revision(
    authority, clock
) -> None:
    _, _, first = approved(authority)
    sink = CountingSink()
    first_claim = DispatchAdapter(authority, sink).send(first.request_id, TEXT)
    # The effect happened, but no receipt was recorded before the reopen.
    authority.close()

    reopened = FakeAuthority(authority.path, now_fn=clock)
    try:
        # A refreshed grant and a fresh sibling approval still cannot repeat
        # the same target revision.
        reopened.grant(
            tenant=TENANT, actor=ACTOR, target_id=TARGET_ID, enabled=True
        )
        sibling = request(reopened)
        approve(reopened, sibling)
        adapter = DispatchAdapter(reopened, sink)

        check_error(
            "already_dispatched",
            lambda: adapter.send(sibling.request_id, TEXT),
        )
        check_error(
            "already_claimed",
            lambda: reopened.claim(first.request_id, text=TEXT),
        )
        assert sink.count == 1
        assert (
            reopened.get_claim(first.request_id).claim_id == first_claim.claim_id  # type: ignore[union-attr]
        )

        # A new edited revision is a new logical fake action.
        reopened.update_target(
            tenant=TENANT, target_id=TARGET_ID, text="new revision text"
        )
        fresh = request(reopened)
        approve(reopened, fresh)
        new_claim = adapter.send(fresh.request_id, "new revision text")
        assert new_claim.binding.action_revision == 2
        assert sink.sent == [TEXT, "new revision text"]
    finally:
        reopened.close()


def test_reopen_preserves_claim_and_never_redispatches(authority, clock) -> None:
    _, _, approval = approved(authority)
    claim = authority.claim(approval.request_id, text=TEXT)
    authority.close()

    reopened = FakeAuthority(authority.path, now_fn=clock)
    try:
        check_error(
            "already_claimed",
            lambda: reopened.claim(approval.request_id, text=TEXT),
        )
        stored = reopened.get_claim(approval.request_id)
        assert stored is not None
        assert stored.claim_id == claim.claim_id
        assert stored.uncertain is True
        assert stored.receipt is None
    finally:
        reopened.close()


def test_lost_ack_is_uncertain_and_not_retried(authority, clock) -> None:
    _, _, approval = approved(authority)
    sink = CountingSink()
    claim = DispatchAdapter(authority, sink).send(approval.request_id, TEXT)
    # The effect happened, but no receipt was recorded.
    authority.close()

    reopened = FakeAuthority(authority.path, now_fn=clock)
    try:
        check_error(
            "already_claimed",
            lambda: reopened.claim(approval.request_id, text=TEXT),
        )
        stored = reopened.get_claim(approval.request_id)
        assert stored is not None
        assert stored.claim_id == claim.claim_id
        assert stored.uncertain is True
        assert stored.receipt is None
        assert sink.count == 1
    finally:
        reopened.close()


def test_concurrent_claim_has_exactly_one_winner(authority, clock) -> None:
    _, _, approval = approved(authority)
    barrier = threading.Barrier(8)
    attempts = 8

    def attempt() -> str:
        barrier.wait()
        try:
            authority.claim(approval.request_id, text=TEXT)
            return "won"
        except FakeAuthorityError as exc:
            assert exc.code == "already_claimed"
            return "already"

    with ThreadPoolExecutor(max_workers=attempts) as pool:
        results = list(pool.map(lambda _unused: attempt(), range(attempts)))

    assert results.count("won") == 1
    assert results.count("already") == attempts - 1

    stored = authority.get_claim(approval.request_id)
    assert stored is not None
    claim_id = stored.claim_id

    authority.close()
    reopened = FakeAuthority(authority.path, now_fn=clock)
    try:
        assert reopened.get_claim(approval.request_id).claim_id == claim_id  # type: ignore[union-attr]
    finally:
        reopened.close()


# ---------------------------------------------------------------------------
# Defensive limits
# ---------------------------------------------------------------------------


def test_unknown_records_and_metadata_are_fixed_codes(authority, tmp_path) -> None:
    check_error(
        "unknown_target",
        lambda: authority.update_target(
            tenant=TENANT, target_id="missing", text=TEXT
        ),
    )
    check_error("unknown_request", lambda: authority.get_request("missing"))
    check_error(
        "unknown_claim",
        lambda: authority.record_delivered("missing", "fake-ack"),
    )
    check_error(
        "metadata",
        lambda: authority.register_target(
            tenant="bad tenant", target_id=TARGET_ID, text=TEXT
        ),
    )
    check_error(
        "metadata",
        lambda: authority.register_target(
            tenant=TENANT, target_id="bad/target", text=TEXT
        ),
    )
    check_error(
        "ttl",
        lambda: FakeAuthority(tmp_path / "bad.sqlite3", default_ttl_seconds=0),
    )

    register(authority)
    check_error(
        "ttl",
        lambda: authority.request(
            tenant=TENANT, actor=ACTOR, target_id=TARGET_ID, ttl_seconds=0
        ),
    )
    check_error(
        "payload",
        lambda: authority.register_target(
            tenant=TENANT, target_id="target-02", text=3
        ),
    )


def test_tampered_stored_binding_fails_closed(authority) -> None:
    register(authority)
    approval = request(authority)

    connection = sqlite3.connect(authority.path)
    try:
        connection.execute(
            "UPDATE approvals SET payload_digest = ? WHERE request_id = ?",
            ("not-a-digest", approval.request_id),
        )
        connection.commit()
    finally:
        connection.close()

    check_error(
        "tampered", lambda: authority.get_request(approval.request_id)
    )
