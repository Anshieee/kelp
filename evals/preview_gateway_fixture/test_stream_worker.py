"""Black-box subprocess tests for the preview stream worker and revocation operator."""

import importlib.util
import json
import os
import select
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import time
import unittest
from contextlib import closing
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).resolve().with_name("stream_worker.py")
REVOKE_SCRIPT = Path(__file__).resolve().with_name("revoke_worker.py")
FRAME_LIMIT = 16 * 1024
TIMEOUT = 5
GRANTED = "fictional-opaque-credential-g"
UNGRANTED = "fictional-opaque-credential-u"
GRANTED_ID = "84a0fe28-a0f3-47d8-b220-11ad5cabaf95"
UNGRANTED_ID = "d13345be-7090-4e2b-a838-30cce79d9021"
PROMPT = "Fictional private prompt for the streaming fixture."
MARKER = "KELP_SYNTHETIC_STREAM_CANARY"
MODEL = "kelp-preview-text-1"
REQUEST_ID = "6eb42dc0-3bd5-4771-93a2-96358c63c041"
REVOCATION = b'{"v":1,"type":"revocation","code":"committed","account_id":"'
REVOKE_STORE = "preview-worker.sqlite3"


def command(op, **fields):
    return {"v": 1, "op": op, **fields}


def encoded(frame):
    return json.dumps(frame, separators=(",", ":")).encode("ascii") + b"\n"


def revoke_frame(account_id=GRANTED_ID):
    return command("revoke", account_id=account_id)


def revoke_wire(account_id=GRANTED_ID):
    return encoded(revoke_frame(account_id))


def run_revoke(directory, payload):
    """Run only the fixed operator with no arguments, environment or shell."""
    return subprocess.run(
        ["/usr/bin/python3", "-I", "-B", str(REVOKE_SCRIPT)],
        input=payload,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        cwd=directory,
        env={},
        shell=False,
        timeout=TIMEOUT,
    )


def load_revoke_module():
    """Load the operator in-process for deterministic connection inspection."""
    spec = importlib.util.spec_from_file_location(
        "_kelp_preview_revoke_worker_test", REVOKE_SCRIPT
    )
    if spec is None or spec.loader is None:
        raise ImportError
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class SynchronousTrackingConnection:
    """Proxy a real SQLite connection without adding a fixture runtime hook."""

    def __init__(self, connection, statements, observed):
        self._connection = connection
        self._observed = observed
        connection.set_trace_callback(statements.append)

    def execute(self, sql, parameters=()):
        return self._connection.execute(sql, parameters)

    def close(self):
        try:
            self._observed.append(
                self._connection.execute("PRAGMA synchronous").fetchone()[0]
            )
        finally:
            self._connection.close()


def setup_frame():
    return command(
        "setup",
        accounts=[
            {
                "credential": GRANTED,
                "account_id": GRANTED_ID,
                "expires_at": 4_102_444_800,
                "granted": True,
            },
            {
                "credential": UNGRANTED,
                "account_id": UNGRANTED_ID,
                "expires_at": 4_102_444_800,
                "granted": False,
            },
        ],
    )


def infer_frame(credential=GRANTED, text=PROMPT):
    return command(
        "infer",
        credential=credential,
        payload={"request_id": REQUEST_ID, "model": MODEL, "text": text},
    )


def temporary_directory():
    temp_root = Path("/tmp/opencode")
    return tempfile.TemporaryDirectory(dir=temp_root if temp_root.is_dir() else "/tmp")


class WorkerProcess:
    """Bound every pipe wait and always close and reap the fixed interpreter."""

    def __init__(self, test, *interpreter_args):
        self.test = test
        directory = test.enterContext(temporary_directory())
        self.directory = Path(directory)
        self.db = self.directory / "preview-worker.sqlite3"
        self.child = subprocess.Popen(
            ["/usr/bin/python3", "-I", "-B", *(interpreter_args or (str(SCRIPT),))],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=self.directory,
            env={},
            shell=False,
            bufsize=0,
        )
        test.addCleanup(self.cleanup)
        for stream in (self.child.stdin, self.child.stdout, self.child.stderr):
            os.set_blocking(stream.fileno(), False)
        self.pending = bytearray()
        self.stdout = bytearray()

    def cleanup(self):
        try:
            self.close_input()
            try:
                self.child.wait(timeout=TIMEOUT)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait(timeout=TIMEOUT)
        finally:
            self.child.stdout.close()
            self.child.stderr.close()

    def close_input(self):
        self.child.stdin.close()

    def send(self, frame):
        self.send_raw(json.dumps(frame, separators=(",", ":")).encode("ascii") + b"\n")

    def send_raw(self, data):
        fd = self.child.stdin.fileno()
        deadline = time.monotonic() + TIMEOUT
        pending = memoryview(data)
        while pending:
            _, ready, _ = select.select(
                [], [fd], [], max(0, deadline - time.monotonic())
            )
            self.test.assertTrue(bool(ready), "worker input write timed out")
            try:
                pending = pending[os.write(fd, pending[:4096]) :]
            except BrokenPipeError:
                self.test.fail("worker closed input before the command was delivered")

    def read_chunk(self, stream, deadline, size=4096):
        fd = stream.fileno()
        ready, _, _ = select.select([fd], [], [], max(0, deadline - time.monotonic()))
        self.test.assertTrue(bool(ready), "worker output read timed out")
        try:
            return os.read(fd, size)
        except OSError:
            self.test.fail("worker output read failed")

    def receive(self):
        deadline = time.monotonic() + TIMEOUT
        while b"\n" not in self.pending:
            remaining = FRAME_LIMIT - len(self.pending)
            self.test.assertTrue(remaining > 0, "worker emitted oversized frame")
            chunk = self.read_chunk(self.child.stdout, deadline, min(4096, remaining))
            self.test.assertTrue(bool(chunk), "worker exited before emitting a frame")
            self.pending.extend(chunk)
            self.stdout.extend(chunk)
        line, _, rest = self.pending.partition(b"\n")
        self.pending = rest
        try:
            return json.loads(line)
        except (ValueError, RecursionError):
            self.test.fail("worker emitted malformed JSON")

    def expect(self, frame_type, **fields):
        frame = self.receive()
        expected = {"v": 1, "type": frame_type, **fields}
        self.test.assertTrue(frame == expected, f"unexpected {frame_type} frame")

    def setup(self, frame=None):
        self.send(setup_frame() if frame is None else frame)
        self.expect("ready", fake_sends=0)

    def finish(self, status=0, *, private=()):
        self.close_input()
        self.test.assertFalse(bool(self.pending), "worker emitted extra stdout")
        deadline = time.monotonic() + TIMEOUT
        if not self.child.stdout.closed:
            self.test.assertFalse(
                bool(self.read_chunk(self.child.stdout, deadline)),
                "worker emitted extra stdout",
            )
        self.test.assertFalse(
            bool(self.read_chunk(self.child.stderr, deadline)),
            "worker emitted stderr",
        )
        try:
            code = self.child.wait(timeout=TIMEOUT)
        except subprocess.TimeoutExpired:
            self.test.fail("worker did not exit")
        self.test.assertEqual(code, status, "unexpected worker exit status")
        sensitive = tuple(
            item.encode("ascii") for item in (GRANTED, UNGRANTED, PROMPT, *private)
        )
        for source in (
            self.stdout,
            *(file.read_bytes() for file in self.directory.iterdir()),
        ):
            self.test.assertFalse(
                any(value in source for value in sensitive),
                "worker output or durable contents exposed private fixture input",
            )

    def query(self, sql, parameters=()):
        with closing(
            sqlite3.connect(self.db.as_uri() + "?mode=ro", uri=True, timeout=1)
        ) as db:
            return db.execute(sql, parameters).fetchall()

    def expect_accounting(self, *, requests, granted, global_usage):
        self.test.assertTrue(
            self.query(
                "SELECT account_id, state, reserved_units, settled_units FROM requests"
            )
            == requests,
            "unexpected durable request rows",
        )
        self.test.assertTrue(
            self.query(
                "SELECT held_units, spent_units FROM usage WHERE account_id = ?",
                (GRANTED_ID,),
            )
            == [granted],
            "unexpected granted-account totals",
        )
        self.test.assertTrue(
            self.query(
                "SELECT held_units, spent_units FROM usage WHERE account_id = ?",
                (UNGRANTED_ID,),
            )
            == [(0, 0)],
            "unexpected ungranted-account totals",
        )
        self.test.assertTrue(
            self.query("SELECT held_units, spent_units FROM global_usage")
            == [global_usage],
            "unexpected global totals",
        )

    def store_snapshot(self):
        """Return every durable row the fixture may mutate, in fixed order."""
        return {
            "accounts": self.query(
                "SELECT account_id, credential_hash, credential_revoked,"
                " credential_expires_at, grant_limit_units, grant_expires_at,"
                " paused, created_at FROM accounts ORDER BY account_id"
            ),
            "usage": self.query(
                "SELECT account_id, held_units, spent_units FROM usage ORDER BY account_id"
            ),
            "global_usage": self.query(
                "SELECT singleton, limit_units, held_units, spent_units, paused"
                " FROM global_usage"
            ),
            "requests": self.query(
                "SELECT account_id, request_id, model, reserved_units, settled_units,"
                " state, created_at, expires_at, dispatched_at, updated_at"
                " FROM requests ORDER BY id"
            ),
        }

    def assert_store_unchanged(self, before):
        after = self.store_snapshot()
        for name, rows in before.items():
            self.test.assertEqual(after[name], rows, f"unexpected {name} mutation")


class StreamWorkerTests(unittest.TestCase):
    def test_ungranted_credential_cannot_reserve_or_dispatch(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.send(infer_frame(UNGRANTED))
        worker.expect("result", code="preview_not_enabled", fake_sends=0)
        worker.expect_accounting(requests=[], granted=(0, 0), global_usage=(0, 0))
        worker.finish()

    def test_first_delta_follows_commit_and_usable_usage_precedes_success(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.send(infer_frame())
        worker.expect("delta", text="Hello, ")
        worker.expect_accounting(
            requests=[(GRANTED_ID, "dispatched", 5, None)],
            granted=(5, 0),
            global_usage=(5, 0),
        )
        worker.send(command("continue"))
        worker.expect("delta", text="KELP_SYNTHETIC_")
        worker.expect("delta", text="STREAM_CANARY")
        worker.expect("result", code="settled", fake_sends=1, usage_units=3)
        worker.expect_accounting(
            requests=[(GRANTED_ID, "settled", 5, 3)],
            granted=(0, 3),
            global_usage=(0, 3),
        )

        # Different JSON field order must not alter the canonical fingerprint.
        duplicate = infer_frame()
        duplicate["payload"] = dict(reversed(tuple(duplicate["payload"].items())))
        worker.send(dict(reversed(tuple(duplicate.items()))))
        worker.expect("result", code="duplicate", fake_sends=1)
        changed = "A second fictional private prompt."
        worker.send(infer_frame(text=changed))
        worker.expect("result", code="request_id_conflict", fake_sends=1)
        worker.expect_accounting(
            requests=[(GRANTED_ID, "settled", 5, 3)],
            granted=(0, 3),
            global_usage=(0, 3),
        )
        worker.finish(private=(changed,))

    def test_cancel_and_eof_after_partial_cannot_manufacture_success(self):
        for action, code in (("cancel", "cancelled"), ("EOF", "input_eof")):
            with self.subTest(action=action):
                worker = WorkerProcess(self)
                worker.setup()
                worker.send(infer_frame())
                worker.expect("delta", text="Hello, ")
                if action == "cancel":
                    worker.send(command("cancel"))
                else:
                    worker.close_input()
                worker.expect("result", code=code, fake_sends=1)
                worker.expect_accounting(
                    requests=[(GRANTED_ID, "uncertain", 5, None)],
                    granted=(0, 5),
                    global_usage=(0, 5),
                )
                worker.finish()

    def test_hard_sigkill_preserves_dispatched_charge_without_settlement(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.send(infer_frame())
        worker.expect("delta", text="Hello, ")
        # The read-only helper proves the dispatch is committed and holding
        # units before the child is killed.
        worker.expect_accounting(
            requests=[(GRANTED_ID, "dispatched", 5, None)],
            granted=(5, 0),
            global_usage=(5, 0),
        )
        # Only the owned Python child receives SIGKILL, with no cancel,
        # continue or stdin EOF first, and it is reaped before finish() may
        # close stdin.
        worker.child.kill()
        self.assertEqual(worker.child.wait(timeout=TIMEOUT), -signal.SIGKILL)
        worker.finish(-signal.SIGKILL)
        # Reinspection through fresh read-only connections: same row, still
        # dispatched, units still held, nothing settled.
        self.assertEqual(
            worker.query(
                "SELECT account_id, request_id, reserved_units, settled_units,"
                " state FROM requests"
            ),
            [(GRANTED_ID, REQUEST_ID, 5, None, "dispatched")],
        )
        worker.expect_accounting(
            requests=[(GRANTED_ID, "dispatched", 5, None)],
            granted=(5, 0),
            global_usage=(5, 0),
        )

    def test_closed_output_after_first_delta_still_charges_full_cost(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.send(infer_frame())
        worker.expect("delta", text="Hello, ")
        worker.child.stdout.close()
        worker.send(command("continue"))
        # The child must exit with stdin still open, not wait for another frame.
        self.assertEqual(worker.child.wait(timeout=TIMEOUT), 1)
        worker.expect_accounting(
            requests=[(GRANTED_ID, "uncertain", 5, None)],
            granted=(0, 5),
            global_usage=(0, 5),
        )
        worker.finish(1)

    def test_startup_requires_the_sibling_and_redacts_import_failure(self):
        private = "FICTIONAL_PRIVATE_DEPENDENCY_FAILURE"
        with temporary_directory() as directory:
            fixture = Path(directory)
            script = shutil.copyfile(SCRIPT, fixture / SCRIPT.name)
            sibling = fixture / "gateway.py"
            ambient = fixture / "ambient"
            ambient.mkdir()
            (ambient / "gateway.py").write_text(
                "Gateway = UpstreamRequest = UpstreamResult = object\n",
                encoding="utf-8",
            )
            for case, interpreter_args in (
                ("missing", (str(script),)),
                (
                    "missing-with-ambient",
                    (
                        "-c",
                        "import runpy, sys;"
                        "sys.path.append(sys.argv[1]);"
                        "runpy.run_path(sys.argv[2], run_name='__main__')",
                        str(ambient),
                        str(script),
                    ),
                ),
                ("raises", (str(script),)),
            ):
                with self.subTest(case=case):
                    if case == "raises":
                        sibling.write_text(
                            f"raise RuntimeError({private!r})\n",
                            encoding="utf-8",
                        )
                    worker = WorkerProcess(self, *interpreter_args)
                    worker.close_input()
                    worker.expect("error", code="worker_failure", fake_sends=0)
                    worker.finish(1, private=(private,))
                    self.assertFalse(
                        worker.db.exists(), "failed import created a store"
                    )

    def test_marker_prompt_is_rejected_without_reserving_or_dispatching(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.send(infer_frame(text=PROMPT + MARKER))
        worker.expect("result", code="invalid_payload", fake_sends=0)
        worker.expect_accounting(requests=[], granted=(0, 0), global_usage=(0, 0))
        worker.finish(private=(MARKER,))

    def test_unknown_and_expired_credentials_fail_closed(self):
        worker = WorkerProcess(self)
        setup = setup_frame()
        setup["accounts"][0]["expires_at"] = 0
        worker.setup(setup)
        unknown = "fictional-opaque-unknown-credential"
        for credential in (unknown, GRANTED):
            worker.send(infer_frame(credential))
            worker.expect("result", code="invalid_credential", fake_sends=0)
        worker.expect_accounting(requests=[], granted=(0, 0), global_usage=(0, 0))
        worker.finish(private=(unknown,))

    def test_exact_frame_cap_accepts_lf_and_rejects_one_byte_more(self):
        raw = b'{"v":1,"op":"cancel"}'
        for excess, code in ((0, "invalid_phase"), (1, "invalid_frame")):
            with self.subTest(excess=excess):
                worker = WorkerProcess(self)
                worker.setup()
                wire = raw.ljust(FRAME_LIMIT - 1 + excess) + b"\n"
                # Send the last two bytes together so a fail-fast reader
                # cannot close its pipe before the oversized LF is written.
                worker.send_raw(wire[:-2])
                worker.send_raw(wire[-2:])
                worker.expect("error", code=code, fake_sends=0)
                worker.finish(2)

    def test_bad_parser_inputs_never_provision_or_echo(self):
        for label, wire in (
            ("utf8", b'{"v":1,"op":"\xff"}\n'),
            ("duplicate", b'{"v":1,"v":1,"op":"setup"}\n'),
            ("top-level-array", b"[]\n"),
            ("unterminated", b'{"v":1,"op":"setup"}'),
            ("crlf", b'{"v":1,"op":"setup"}\r\n'),
            ("nonfinite", b'{"v":NaN,"op":"setup"}\n'),
            ("deep", b"[" * 1500 + b"]" * 1500 + b"\n"),
            ("syntax", b"{\n"),
            ("escaped-key-duplicate", b'{"v":1,"\\u0076":1,"op":"setup"}\n'),
            ("bool-version", b'{"v":true,"op":"setup"}\n'),
            ("float-version", b'{"v":1.0,"op":"setup"}\n'),
            ("unknown-version", b'{"v":2,"op":"setup"}\n'),
            ("unknown-op", b'{"v":1,"op":"provision"}\n'),
            ("unknown-field", b'{"v":1,"op":"setup","accounts":[],"extra":0}\n'),
        ):
            with self.subTest(case=label):
                worker = WorkerProcess(self)
                worker.send_raw(wire)
                if label == "unterminated":
                    worker.close_input()
                worker.expect("error", code="invalid_frame", fake_sends=0)
                self.assertFalse(
                    worker.db.exists(), "invalid frame provisioned a store"
                )
                worker.finish(2)

    def test_invalid_setup_records_do_not_partially_provision(self):
        for label, field, value in (
            ("duplicate-account", "account_id", GRANTED_ID),
            ("duplicate-credential", "credential", GRANTED),
            ("unknown-account-field", "unexpected", 0),
            ("capitalized-account", "account_id", "Fictional"),
            ("slug-account", "account_id", "fictional-ungranted"),
            ("uppercase-uuid", "account_id", UNGRANTED_ID.upper()),
            ("hyphenless-uuid", "account_id", UNGRANTED_ID.replace("-", "")),
            ("short-credential", "credential", "fake"),
            ("short-expiry-type", "expires_at", True),
            ("too-large-expiry", "expires_at", 2**63),
            ("double-grant", "granted", True),
            ("grant-not-bool", "granted", 0),
            ("wrong-account-count", None, None),
        ):
            with self.subTest(case=label):
                worker = WorkerProcess(self)
                frame = setup_frame()
                if field is None:
                    frame["accounts"].pop()
                else:
                    frame["accounts"][1][field] = value
                worker.send(frame)
                worker.expect("error", code="invalid_frame", fake_sends=0)
                self.assertFalse(
                    worker.db.exists(), "invalid setup provisioned a store"
                )
                worker.finish(2)

    def test_infer_before_setup_and_second_setup_are_wrong_phase(self):
        for initialized in (False, True):
            with self.subTest(initialized=initialized):
                worker = WorkerProcess(self)
                if initialized:
                    worker.setup()
                worker.send(setup_frame() if initialized else infer_frame())
                worker.expect("error", code="invalid_phase", fake_sends=0)
                if initialized:
                    worker.expect_accounting(
                        requests=[], granted=(0, 0), global_usage=(0, 0)
                    )
                    self.assertEqual(
                        worker.query("SELECT count(*) FROM accounts"), [(2,)]
                    )
                else:
                    self.assertFalse(
                        worker.db.exists(), "bad phase provisioned a store"
                    )
                worker.finish(2)

    def test_infer_rejects_nested_duplicate_or_client_supplied_identity(self):
        for label in ("duplicate-text", "payload-identity", "frame-identity"):
            with self.subTest(case=label):
                worker = WorkerProcess(self)
                worker.setup()
                frame = infer_frame()
                if label == "duplicate-text":
                    raw = json.dumps(frame).encode("ascii")
                    worker.send_raw(raw[:-2] + b', "text":"other"}}\n')
                elif label == "payload-identity":
                    frame["payload"]["account_id"] = GRANTED_ID
                    worker.send(frame)
                else:
                    frame["account_id"] = GRANTED_ID
                    worker.send(frame)
                worker.expect("error", code="invalid_frame", fake_sends=0)
                worker.expect_accounting(
                    requests=[], granted=(0, 0), global_usage=(0, 0)
                )
                worker.finish(2)

    def test_wrong_phase_or_malformed_barrier_preserves_durable_cost(self):
        for label, frame, code in (
            ("infer-while-streaming", infer_frame(), "invalid_phase"),
            ("setup-while-streaming", setup_frame(), "invalid_phase"),
            ("extra-barrier-field", command("continue", text=PROMPT), "invalid_frame"),
        ):
            with self.subTest(case=label):
                worker = WorkerProcess(self)
                worker.setup()
                worker.send(infer_frame())
                worker.expect("delta", text="Hello, ")
                worker.send(frame)
                worker.expect("error", code=code, fake_sends=1)
                worker.expect_accounting(
                    requests=[(GRANTED_ID, "uncertain", 5, None)],
                    granted=(0, 5),
                    global_usage=(0, 5),
                )
                worker.finish(2)

    def test_failed_uncertainty_write_takes_precedence_over_barrier_error(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.send(infer_frame())
        worker.expect("delta", text="Hello, ")
        with closing(sqlite3.connect(worker.db, timeout=1)) as db:
            db.execute("""
                CREATE TRIGGER reject_dispatched_to_uncertain
                BEFORE UPDATE OF state ON requests
                WHEN OLD.state = 'dispatched' AND NEW.state = 'uncertain'
                BEGIN
                    SELECT RAISE(ABORT, 'fixture rejected uncertainty write');
                END
            """)
            db.commit()
        worker.send(command("continue", text=PROMPT))
        worker.expect("error", code="accounting_uncertain", fake_sends=1)
        worker.finish(1)
        worker.expect_accounting(
            requests=[(GRANTED_ID, "dispatched", 5, None)],
            granted=(5, 0),
            global_usage=(5, 0),
        )

    def test_revocation_operator_commits_durably_and_denies_the_granted_capability(
        self,
    ):
        worker = WorkerProcess(self)
        worker.setup()
        worker.send(infer_frame())
        worker.expect("delta", text="Hello, ")
        worker.send(command("continue"))
        worker.expect("delta", text="KELP_SYNTHETIC_")
        worker.expect("delta", text="STREAM_CANARY")
        worker.expect("result", code="settled", fake_sends=1, usage_units=3)
        before = worker.store_snapshot()
        expected_wire = REVOCATION + GRANTED_ID.encode("ascii") + b'"}\n'

        result = run_revoke(worker.directory, revoke_wire())
        self.assertEqual(
            (result.returncode, result.stdout, result.stderr),
            (0, expected_wire, b""),
        )
        self.assertEqual(
            worker.query(
                "SELECT account_id, credential_revoked, grant_limit_units,"
                " grant_expires_at, paused, credential_expires_at"
                " FROM accounts ORDER BY account_id"
            ),
            [
                (GRANTED_ID, 1, 100, 4_102_444_800, 0, 4_102_444_800),
                (UNGRANTED_ID, 0, None, None, 0, 4_102_444_800),
            ],
            "revocation changed more than the granted account's durable flag",
        )
        for name in ("usage", "global_usage", "requests"):
            self.assertEqual(
                worker.store_snapshot()[name], before[name], f"revocation {name}"
            )

        # A retry is idempotent and re-confirms the same committed target.
        retry = run_revoke(worker.directory, revoke_wire())
        self.assertEqual(
            (retry.returncode, retry.stdout, retry.stderr),
            (0, expected_wire, b""),
        )

        # The retained inference capability now fails before any delta, fake
        # send or reservation, and the unrelated account keeps its own reason.
        revoked = infer_frame()
        revoked["payload"]["request_id"] = "550e8400-e29b-41d4-a716-446655440030"
        worker.send(revoked)
        worker.expect("result", code="denied", fake_sends=1)
        ungranted = infer_frame(UNGRANTED)
        ungranted["payload"]["request_id"] = "550e8400-e29b-41d4-a716-446655440031"
        worker.send(ungranted)
        worker.expect("result", code="preview_not_enabled", fake_sends=1)
        worker.expect_accounting(
            requests=[(GRANTED_ID, "settled", 5, 3)],
            granted=(0, 3),
            global_usage=(0, 3),
        )
        worker.finish()

    def test_revocation_frame_cap_accepts_exact_and_rejects_one_byte_more(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.finish()
        before = worker.store_snapshot()

        def padded(account_id, size):
            raw = revoke_wire(account_id)[:-1]
            self.assertLess(len(raw) + 1, size)
            return raw + b" " * (size - 1 - len(raw)) + b"\n"

        # The oversized frame targets the unrelated account, so even an
        # accidental acceptance is caught by the unchanged snapshot.
        oversized = padded(UNGRANTED_ID, FRAME_LIMIT + 1)
        self.assertEqual(len(oversized), FRAME_LIMIT + 1)
        self.assertEqual(json.loads(oversized[:-1]), revoke_frame(UNGRANTED_ID))
        result = run_revoke(worker.directory, oversized)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((result.stdout, result.stderr), (b"", b""))
        worker.assert_store_unchanged(before)

        exact = padded(GRANTED_ID, FRAME_LIMIT)
        self.assertEqual(len(exact), FRAME_LIMIT)
        self.assertEqual(json.loads(exact[:-1]), revoke_frame(GRANTED_ID))
        result = run_revoke(worker.directory, exact)
        expected = REVOCATION + GRANTED_ID.encode("ascii") + b'"}\n'
        self.assertEqual(
            (result.returncode, result.stdout, result.stderr),
            (0, expected, b""),
        )
        self.assertEqual(
            worker.query(
                "SELECT account_id, credential_revoked FROM accounts"
                " ORDER BY account_id"
            ),
            [(GRANTED_ID, 1), (UNGRANTED_ID, 0)],
        )

    def test_revocation_operator_waits_for_eof_before_acknowledging(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.finish()
        child = subprocess.Popen(
            ["/usr/bin/python3", "-I", "-B", str(REVOKE_SCRIPT)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=worker.directory,
            env={},
            shell=False,
            bufsize=0,
        )
        try:
            child.stdin.write(revoke_wire())
            child.stdin.flush()
            # A complete frame is not enough: the operator must wait for EOF
            # before it can rule out a trailing byte. The quiet window is
            # bounded; the read-only flag is the deterministic gate.
            ready, _, _ = select.select([child.stdout], [], [], 0.25)
            self.assertFalse(bool(ready), "operator acknowledged before EOF")
            self.assertEqual(
                worker.query(
                    "SELECT account_id, credential_revoked FROM accounts"
                    " ORDER BY account_id"
                ),
                [(GRANTED_ID, 0), (UNGRANTED_ID, 0)],
                "operator changed the store before EOF",
            )
            child.stdin.close()
            child.stdin = None  # Python 3.12 communicate() flushes a non-None stdin.
            stdout, stderr = child.communicate(timeout=TIMEOUT)
            expected = REVOCATION + GRANTED_ID.encode("ascii") + b'"}\n'
            self.assertEqual((stdout, stderr), (expected, b""))
            self.assertEqual(child.returncode, 0)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=TIMEOUT)
            for stream in (child.stdin, child.stdout, child.stderr):
                if stream is not None and not stream.closed:
                    stream.close()

    def test_revocation_operator_pins_full_synchronous_before_begin(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.finish()
        module = load_revoke_module()
        statements = []
        observed = []
        real_connect = sqlite3.connect

        def connect(*args, **kwargs):
            connection = real_connect(*args, **kwargs)
            # The host build may start at NORMAL; the operator must raise it
            # on its own connection instead of inheriting that default.
            connection.execute("PRAGMA synchronous = NORMAL")
            return SynchronousTrackingConnection(connection, statements, observed)

        with (
            mock.patch.object(module, "DB_NAME", str(worker.db)),
            mock.patch.object(module.sqlite3, "connect", side_effect=connect),
        ):
            module.commit_revocation(GRANTED_ID)

        self.assertEqual(observed, [2], "operator connection did not end at FULL")
        self.assertEqual(
            worker.query(
                "SELECT credential_revoked FROM accounts WHERE account_id = ?",
                (GRANTED_ID,),
            ),
            [(1,)],
        )
        normalized = [statement.strip().upper() for statement in statements]
        self.assertIn("PRAGMA SYNCHRONOUS = FULL", normalized)
        self.assertLess(
            normalized.index("PRAGMA SYNCHRONOUS = FULL"),
            normalized.index("BEGIN IMMEDIATE"),
            "synchronous must be pinned before the write transaction",
        )

    def test_revocation_refuses_an_unconfirmed_synchronous_readback(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.finish()
        before = worker.store_snapshot()
        module = load_revoke_module()
        real_connect = sqlite3.connect

        class UnconfirmedSynchronousConnection:
            def __init__(self, connection):
                self._connection = connection

            def execute(self, sql, parameters=()):
                if sql == "PRAGMA synchronous":
                    return type(
                        "UnconfirmedCursor", (), {"fetchone": lambda self: (1,)}
                    )()
                return self._connection.execute(sql, parameters)

            def close(self):
                self._connection.close()

        def connect(*args, **kwargs):
            return UnconfirmedSynchronousConnection(real_connect(*args, **kwargs))

        with (
            mock.patch.object(module, "DB_NAME", str(worker.db)),
            mock.patch.object(module.sqlite3, "connect", side_effect=connect),
        ):
            with self.assertRaises(module.Refused):
                module.commit_revocation(GRANTED_ID)

        worker.assert_store_unchanged(before)

    def test_revocation_commit_times_out_under_a_reader_lock_and_recovers(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.finish()
        # The worker is gone. Convert the existing store to a rollback journal
        # so a reader's SHARED lock is held through COMMIT, unlike WAL.
        with closing(sqlite3.connect(worker.db, timeout=1, isolation_level=None)) as db:
            self.assertEqual(
                db.execute("PRAGMA journal_mode = DELETE").fetchone(), ("delete",)
            )
        before = worker.store_snapshot()
        reader = sqlite3.connect(worker.db, timeout=1, isolation_level=None)
        try:
            reader.execute("BEGIN")
            reader.execute("SELECT count(*) FROM accounts").fetchone()
            # Prove this lock regime admits a writer's BEGIN IMMEDIATE and
            # UPDATE; only COMMIT should need the reader to leave. The probe
            # rolls back and leaves the durable snapshot untouched.
            probe = sqlite3.connect(worker.db, timeout=1, isolation_level=None)
            try:
                probe.execute("BEGIN IMMEDIATE")
                probe.execute(
                    "UPDATE accounts SET credential_revoked = 1 WHERE account_id = ?",
                    (GRANTED_ID,),
                )
                probe.execute("ROLLBACK")
            finally:
                probe.close()
            worker.assert_store_unchanged(before)
            # The reader lets the operator acquire the reserved lock and apply
            # its UPDATE, but COMMIT cannot get the exclusive lock before the
            # operator's bounded busy timeout. It must not acknowledge.
            result = run_revoke(worker.directory, revoke_wire())
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual((result.stdout, result.stderr), (b"", b""))
            worker.assert_store_unchanged(before)
        finally:
            if reader.in_transaction:
                reader.execute("ROLLBACK")
            reader.close()

        # Positive control: releasing the reader lets the same bounded
        # operator commit and acknowledge exactly once.
        result = run_revoke(worker.directory, revoke_wire())
        expected = REVOCATION + GRANTED_ID.encode("ascii") + b'"}\n'
        self.assertEqual(
            (result.returncode, result.stdout, result.stderr),
            (0, expected, b""),
        )
        self.assertEqual(
            worker.query(
                "SELECT account_id, credential_revoked FROM accounts"
                " ORDER BY account_id"
            ),
            [(GRANTED_ID, 1), (UNGRANTED_ID, 0)],
        )

    def test_revocation_operator_refuses_malformed_unknown_and_crossed_frames(
        self,
    ):
        worker = WorkerProcess(self)
        worker.setup()
        worker.finish()
        before = worker.store_snapshot()
        duplicate = (
            b'{"v":1,"op":"revoke","account_id":"'
            + GRANTED_ID.encode("ascii")
            + b'","account_id":"'
            + UNGRANTED_ID.encode("ascii")
            + b'"}\n'
        )
        cases = {
            "empty": b"",
            "duplicate-key": duplicate,
            "escaped-duplicate": b'{"v":1,"\\u0076":1,"op":"revoke",'
            b'"account_id":"' + GRANTED_ID.encode("ascii") + b'"}\n',
            "extra-field": encoded(
                revoke_frame() | {"credential": GRANTED, "extra": 0}
            ),
            "missing-field": encoded({"v": 1, "op": "revoke"}),
            "trailing-byte": revoke_wire() + b" ",
            "trailing-frame": revoke_wire() + revoke_wire(),
            "trailing-newline": revoke_wire() + b"\n",
            "crlf": revoke_wire().replace(b"\n", b"\r\n"),
            "no-newline": revoke_wire()[:-1],
            "infer-frame": encoded(infer_frame()),
            "setup-frame": encoded(setup_frame()),
            "unknown-op": encoded({"v": 1, "op": "provision"}),
            "bool-version": encoded(revoke_frame() | {"v": True}),
            "float-version": encoded(revoke_frame() | {"v": 1.0}),
            "wrong-version": encoded(revoke_frame() | {"v": 2}),
            "nan": b'{"v":1,"op":"revoke","account_id":NaN}\n',
            "non-string-target": encoded(revoke_frame() | {"account_id": 1}),
            "uppercase-target": revoke_wire(GRANTED_ID.upper()),
            "hyphenless-target": revoke_wire(GRANTED_ID.replace("-", "")),
            "slug-target": revoke_wire("fictional-granted-account"),
            "unknown-target": revoke_wire("550e8400-e29b-41d4-a716-446655440099"),
        }
        for label, wire in cases.items():
            with self.subTest(case=label):
                result = run_revoke(worker.directory, wire)
                self.assertNotEqual(result.returncode, 0, label)
                self.assertEqual((result.stdout, result.stderr), (b"", b""), label)
                self.assertEqual(
                    worker.query("SELECT count(*) FROM accounts"), [(2,)], label
                )
        with self.subTest(case="extra-argument"):
            result = subprocess.run(
                ["/usr/bin/python3", "-I", "-B", str(REVOKE_SCRIPT), GRANTED_ID],
                input=revoke_wire(),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                cwd=worker.directory,
                env={},
                shell=False,
                timeout=TIMEOUT,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual((result.stdout, result.stderr), (b"", b""))
        worker.assert_store_unchanged(before)

    def test_management_and_inference_frames_cannot_cross_wires(self):
        crossed = revoke_frame()

        before_setup = WorkerProcess(self)
        before_setup.send(crossed)
        before_setup.expect("error", code="invalid_frame", fake_sends=0)
        self.assertFalse(
            before_setup.db.exists(), "management frame provisioned a stream store"
        )
        before_setup.finish(2)

        worker = WorkerProcess(self)
        worker.setup()
        before = worker.store_snapshot()
        worker.send(crossed)
        worker.expect("error", code="invalid_frame", fake_sends=0)
        self.assertEqual(worker.store_snapshot(), before)
        worker.finish(2)

        result = run_revoke(worker.directory, encoded(infer_frame()))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((result.stdout, result.stderr), (b"", b""))
        worker.assert_store_unchanged(before)

    def test_revocation_operator_requires_an_existing_private_regular_store(self):
        with temporary_directory() as empty:
            result = run_revoke(empty, revoke_wire())
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual((result.stdout, result.stderr), (b"", b""))
            self.assertEqual(list(Path(empty).iterdir()), [])

        worker = WorkerProcess(self)
        worker.setup()
        worker.finish()
        before = worker.store_snapshot()

        with temporary_directory() as link_directory:
            os.symlink(worker.db, Path(link_directory) / REVOKE_STORE)
            result = run_revoke(link_directory, revoke_wire())
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual((result.stdout, result.stderr), (b"", b""))

        os.chmod(worker.db, 0o640)
        try:
            result = run_revoke(worker.directory, revoke_wire())
        finally:
            os.chmod(worker.db, 0o600)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((result.stdout, result.stderr), (b"", b""))
        worker.assert_store_unchanged(before)

    def test_failed_revocation_update_emits_no_acknowledgement(self):
        worker = WorkerProcess(self)
        worker.setup()
        worker.finish()
        with closing(sqlite3.connect(worker.db, timeout=1)) as db:
            db.execute("""
                CREATE TRIGGER reject_revocation_update
                BEFORE UPDATE OF credential_revoked ON accounts
                BEGIN
                    SELECT RAISE(ABORT, 'fixture rejected revocation');
                END
            """)
            db.commit()
        before = worker.store_snapshot()
        result = run_revoke(worker.directory, revoke_wire())
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((result.stdout, result.stderr), (b"", b""))
        worker.assert_store_unchanged(before)

    def test_lost_acknowledgement_is_unconfirmed_but_revocation_is_durable(self):
        worker = WorkerProcess(self)
        worker.setup()
        before = worker.store_snapshot()
        # No process ever holds the read end, so the operator's post-commit
        # write must fail after the durable UPDATE.
        read_fd, write_fd = os.pipe()
        os.close(read_fd)
        child = subprocess.Popen(
            ["/usr/bin/python3", "-I", "-B", str(REVOKE_SCRIPT)],
            stdin=subprocess.PIPE,
            stdout=write_fd,
            stderr=subprocess.PIPE,
            cwd=worker.directory,
            env={},
            shell=False,
            bufsize=0,
        )
        os.close(write_fd)
        try:
            child.stdin.write(revoke_wire())
            child.stdin.close()
            self.assertNotEqual(child.wait(timeout=TIMEOUT), 0)
            self.assertEqual(child.stderr.read(), b"")
        finally:
            child.stderr.close()
            if child.poll() is None:
                child.kill()
                child.wait(timeout=TIMEOUT)

        self.assertEqual(
            worker.query(
                "SELECT account_id, credential_revoked FROM accounts"
                " ORDER BY account_id"
            ),
            [(GRANTED_ID, 1), (UNGRANTED_ID, 0)],
        )
        for name in ("usage", "global_usage", "requests"):
            self.assertEqual(worker.store_snapshot()[name], before[name], name)
        worker.send(infer_frame())
        worker.expect("result", code="denied", fake_sends=0)
        worker.finish()
