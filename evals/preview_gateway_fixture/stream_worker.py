"""Disposable stdio streaming fixture, not a production gateway or server."""

import importlib.util
import json
import os
import secrets
import sys
import time
import uuid
from pathlib import Path

FRAME_LIMIT = 16 * 1024
DB_NAME = "preview-worker.sqlite3"
MODEL = "kelp-preview-text-1"
PRICE = 5
USAGE = 3
BUDGET = 100
FAKE_MARKER = "KELP_SYNTHETIC_STREAM_CANARY"  # Matches Rust stream_boundary.rs.
FIELDS = {
    "setup": {"v", "op", "accounts"},
    "infer": {"v", "op", "credential", "payload"},
    "continue": {"v", "op"},
    "cancel": {"v", "op"},
}
ACCOUNT_FIELDS = {"account_id", "credential", "expires_at", "granted"}
PAYLOAD_FIELDS = {"request_id", "model", "text"}
DENIAL_CODES = {
    "no_grant": "preview_not_enabled",
    "grant_expired": "preview_not_enabled",
    "invalid_credential": "invalid_credential",
    "credential_expired": "invalid_credential",
    "invalid_payload": "invalid_payload",
    "unknown_price": "unsupported_model",
    "budget_exceeded": "budget_exceeded",
    "store_failure": "store_failure",
}


class ProtocolError(Exception):
    """Only fixed, content-free protocol codes may cross the worker boundary."""


class AccountingUncertain(Exception):
    """The post-dispatch uncertainty transition was not confirmed."""


def load_gateway():
    path = Path(__file__).resolve().with_name("gateway.py")
    spec = importlib.util.spec_from_file_location("_kelp_preview_fixture_gateway", path)
    if spec is None or spec.loader is None:
        raise ImportError
    module = importlib.util.module_from_spec(spec)
    # Dataclasses resolve postponed annotations through their defining module.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def exact_object(value, fields):
    return isinstance(value, dict) and set(value) == fields


def unique_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ProtocolError("invalid_frame")
        obj[key] = value
    return obj


def reject_constant(_value):
    raise ProtocolError("invalid_frame")


def read_command():
    wire = sys.stdin.buffer.readline(FRAME_LIMIT)
    if not wire:
        return None
    if not wire.endswith(b"\n") or wire.endswith(b"\r\n"):
        raise ProtocolError("invalid_frame")
    try:
        frame = json.loads(
            wire[:-1].decode("utf-8"),
            object_pairs_hook=unique_object,
            parse_constant=reject_constant,
        )
    except (ValueError, RecursionError):
        raise ProtocolError("invalid_frame") from None
    if not isinstance(frame, dict):
        raise ProtocolError("invalid_frame")
    op = frame.get("op")
    version = frame.get("v")
    if (
        type(version) is not int
        or version != 1
        or not isinstance(op, str)
        or op not in FIELDS
        or not exact_object(frame, FIELDS[op])
    ):
        raise ProtocolError("invalid_frame")
    if op == "infer" and not exact_object(frame["payload"], PAYLOAD_FIELDS):
        raise ProtocolError("invalid_frame")
    return frame


def canonical_account_id(value):
    if not isinstance(value, str):
        return False
    try:
        return str(uuid.UUID(value)) == value
    except ValueError:
        return False


def validate_accounts(accounts):
    if not isinstance(accounts, list) or len(accounts) != 2:
        raise ProtocolError("invalid_frame")
    for record in accounts:
        if not exact_object(record, ACCOUNT_FIELDS):
            raise ProtocolError("invalid_frame")
        account_id, credential, expiry, granted = (
            record["account_id"],
            record["credential"],
            record["expires_at"],
            record["granted"],
        )
        if (
            not canonical_account_id(account_id)
            or not isinstance(credential, str)
            or not 16 <= len(credential) <= 128
            or not all(33 <= ord(char) <= 126 for char in credential)
            or type(expiry) is not int
            or not 0 <= expiry <= 2**63 - 1
            or type(granted) is not bool
        ):
            raise ProtocolError("invalid_frame")
    if (
        accounts[0]["account_id"] == accounts[1]["account_id"]
        or accounts[0]["credential"] == accounts[1]["credential"]
        or accounts[0]["granted"] == accounts[1]["granted"]
    ):
        raise ProtocolError("invalid_frame")


def emit(frame_type, **fields):
    wire = json.dumps({"v": 1, "type": frame_type, **fields}, separators=(",", ":"))
    # Raw writes make each delta observable now and avoid buffered shutdown
    # diagnostics if the supervising parent has closed stdout.
    pending = memoryview(wire.encode("ascii") + b"\n")
    while pending:
        pending = pending[os.write(sys.stdout.fileno(), pending) :]


class StreamWorker:
    def __init__(self, gateway_module):
        self.gateway_type = gateway_module.Gateway
        self.upstream_result = gateway_module.UpstreamResult
        self.gateway = None
        self.fake_sends = 0
        self.interruption = None

    def setup(self, accounts):
        validate_accounts(accounts)
        # Never reopen an old store with a new process-local HMAC secret.
        os.close(os.open(DB_NAME, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
        gateway = self.gateway_type(
            DB_NAME,
            secret=secrets.token_bytes(32),
            clock=lambda: int(time.time()),
            upstream=self.fake_stream,
            global_limit_units=BUDGET,
            prices={MODEL: PRICE},
        )
        for record in accounts:
            account_id = record["account_id"]
            expiry = record["expires_at"]
            gateway.register_credential(
                record["credential"], account_id, expires_at=expiry
            )
            if record["granted"]:
                gateway.grant(account_id, limit_units=BUDGET, expires_at=expiry)
        self.gateway = gateway
        emit("ready", fake_sends=self.fake_sends)

    def fake_stream(self, _request):
        # Gateway.claim calls this only after the dispatch transaction commits.
        self.fake_sends += 1
        emit("delta", text="Hello, ")
        try:
            frame = read_command()
            if frame is not None and frame["op"] not in {"continue", "cancel"}:
                raise ProtocolError("invalid_phase")
        except ProtocolError as error:
            self.interruption = error
            # Gateway must durably account for the committed dispatch before
            # the worker reports this failure to its parent.
            return self.upstream_result(text="", usage_units=None)
        if frame is None or frame["op"] == "cancel":
            self.interruption = "input_eof" if frame is None else "cancelled"
            return self.upstream_result(text="", usage_units=None)
        emit("delta", text=FAKE_MARKER[:15])
        emit("delta", text=FAKE_MARKER[15:])
        return self.upstream_result(text="", usage_units=USAGE)

    def result(self, code, **fields):
        emit("result", code=code, fake_sends=self.fake_sends, **fields)

    def infer(self, credential, payload):
        text = payload["text"]
        if isinstance(text, str) and FAKE_MARKER in text:
            self.result("invalid_payload")
            return
        reservation = self.gateway.reserve(credential, payload)
        if reservation.reservation is None:
            if reservation.outcome == "duplicate":
                code = "duplicate"
            elif reservation.outcome == "conflict":
                code = "request_id_conflict"
            else:
                code = DENIAL_CODES.get(reservation.reason, "denied")
            self.result(code)
            return

        self.interruption = None
        claim = self.gateway.claim(credential, reservation.reservation)
        if isinstance(self.interruption, ProtocolError):
            # A barrier error must not hide an unconfirmed accounting write.
            if claim.outcome != "uncertain" or claim.state != "uncertain":
                raise AccountingUncertain
            raise self.interruption
        if claim.outcome == "dispatched" and claim.state == "settled":
            self.result("settled", usage_units=claim.usage_units)
        elif claim.outcome == "uncertain":
            if claim.state == "uncertain" and self.interruption is not None:
                self.result(self.interruption)
            else:
                self.result("uncertain")
        else:
            self.result(DENIAL_CODES.get(claim.reason, "denied"))

    def run(self):
        while (frame := read_command()) is not None:
            op = frame["op"]
            if self.gateway is None and op == "setup":
                self.setup(frame["accounts"])
            elif self.gateway is not None and op == "infer":
                self.infer(frame["credential"], frame["payload"])
            else:
                raise ProtocolError("invalid_phase")


def main():
    worker = None
    try:
        worker = StreamWorker(load_gateway())
        worker.run()
    except ProtocolError as error:
        code, status = error.args[0], 2
    except AccountingUncertain:
        code, status = "accounting_uncertain", 1
    except Exception:
        code, status = "worker_failure", 1
    else:
        return 0
    try:
        emit("error", code=code, fake_sends=0 if worker is None else worker.fake_sends)
    except OSError:
        return 1
    return status


if __name__ == "__main__":
    raise SystemExit(main())
