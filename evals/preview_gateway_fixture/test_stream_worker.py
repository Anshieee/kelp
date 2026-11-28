"""Black-box subprocess tests for the disposable preview stream worker."""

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

SCRIPT = Path(__file__).resolve().with_name("stream_worker.py")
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


def command(op, **fields):
    return {"v": 1, "op": op, **fields}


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
