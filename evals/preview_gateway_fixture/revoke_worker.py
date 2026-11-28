"""Fixed one-shot revocation operator for the disposable preview fixture.

This is a test-only process, not a management endpoint. It reads exactly one
bounded request frame from stdin, commits one revocation against the existing
private ``preview-worker.sqlite3`` in its trusted current directory, and then
writes one acknowledgement. It takes no arguments, environment, path, secret
or socket input and never reads a credential. A missing or failed
acknowledgement is not a grant: the caller must treat it as unconfirmed and
reinspect the store through an authorized path.
"""

import importlib.util
import json
import os
import sqlite3
import stat
import sys
from pathlib import Path

DB_NAME = "preview-worker.sqlite3"
BUSY_TIMEOUT_MS = 2000
SYNCHRONOUS_FULL = 2
REVOKE_FIELDS = {"v", "op", "account_id"}


class Refused(Exception):
    """A fixed, content-free refusal; diagnostics never cross this boundary."""


def load_stream_worker():
    """Load the frozen framing helpers by absolute sibling path, never by CWD."""
    path = Path(__file__).resolve().with_name("stream_worker.py")
    spec = importlib.util.spec_from_file_location(
        "_kelp_preview_fixture_stream_worker", path
    )
    if spec is None or spec.loader is None:
        raise ImportError
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def read_target(worker):
    """Accept exactly one bounded revoke frame followed by immediate EOF."""
    wire = sys.stdin.buffer.readline(worker.FRAME_LIMIT)
    if not wire or not wire.endswith(b"\n") or wire.endswith(b"\r\n"):
        raise worker.ProtocolError("invalid_frame")
    if sys.stdin.buffer.read(1):
        raise worker.ProtocolError("invalid_frame")
    try:
        frame = json.loads(
            wire[:-1].decode("utf-8"),
            object_pairs_hook=worker.unique_object,
            parse_constant=worker.reject_constant,
        )
    except (ValueError, RecursionError):
        raise worker.ProtocolError("invalid_frame") from None
    if not worker.exact_object(frame, REVOKE_FIELDS):
        raise worker.ProtocolError("invalid_frame")
    if (
        type(frame["v"]) is not int
        or frame["v"] != 1
        or frame["op"] != "revoke"
        or not worker.canonical_account_id(frame["account_id"])
    ):
        raise worker.ProtocolError("invalid_frame")
    return frame["account_id"]


def check_store():
    """Require the already-provisioned private regular store, never create one."""
    try:
        info = os.lstat(DB_NAME)
    except OSError:
        raise Refused from None
    # A symlink has lstat mode S_IFLNK, so the regular-file test also rejects
    # it. These checks are fixture hygiene, not a same-UID adversary boundary.
    if (
        not stat.S_ISREG(info.st_mode)
        or info.st_uid != os.getuid()
        or info.st_mode & 0o077
    ):
        raise Refused


def commit_revocation(account_id):
    """Commit exactly one idempotent flag update, then close the connection."""
    check_store()
    try:
        connection = sqlite3.connect(
            f"file:{DB_NAME}?mode=rw",
            uri=True,
            timeout=BUSY_TIMEOUT_MS / 1000,
            isolation_level=None,
        )
    except sqlite3.Error:
        raise Refused from None
    try:
        connection.execute(f"PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}")
        # Do not inherit a build-dependent synchronous default. Pin the
        # operator connection to FULL and require the numeric readback before
        # opening the write transaction; a missing confirmation is a refusal.
        connection.execute("PRAGMA synchronous = FULL")
        if connection.execute("PRAGMA synchronous").fetchone()[0] != SYNCHRONOUS_FULL:
            raise Refused
        connection.execute("BEGIN IMMEDIATE")
        changed = connection.execute(
            "UPDATE accounts SET credential_revoked = 1 WHERE account_id = ?",
            (account_id,),
        ).rowcount
        if changed != 1:
            connection.execute("ROLLBACK")
            raise Refused
        connection.execute("COMMIT")
    finally:
        # Confirmation is emitted only after this close returns.
        connection.close()


def emit_committed(account_id):
    wire = (
        json.dumps(
            {
                "v": 1,
                "type": "revocation",
                "code": "committed",
                "account_id": account_id,
            },
            separators=(",", ":"),
        ).encode("ascii")
        + b"\n"
    )
    pending = memoryview(wire)
    while pending:
        pending = pending[os.write(sys.stdout.fileno(), pending) :]


def main():
    if len(sys.argv) != 1:
        return 2
    try:
        account_id = read_target(load_stream_worker())
    except Exception:
        return 2
    try:
        commit_revocation(account_id)
    except Exception:
        return 1
    try:
        emit_committed(account_id)
    except Exception:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
