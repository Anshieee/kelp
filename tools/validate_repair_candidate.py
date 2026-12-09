"""Validate a human-prepared CI repair candidate without checking it out.

The candidate is one commit whose only parent is the exact base commit. This
module reads both immutable trees with Git plumbing, applies a narrow policy,
and writes a patch plus JSON metadata only after every check passes. It never
stages, commits, pushes, fetches, authenticates, runs hooks, or executes
candidate code. It is a static filter, not a sandbox or a secret scanner.
"""

from __future__ import annotations

import argparse
import dataclasses
import difflib
import hashlib
import json
import os
import posixpath
import re
import selectors
import subprocess
import sys
import tempfile
import time
from collections import namedtuple
from datetime import datetime, timezone
from pathlib import Path
from typing import Final

SCHEMA_VERSION: Final = 1
VALIDATOR_PATH: Final = "tools/validate_repair_candidate.py"
VALIDATOR_TEST_PATH: Final = "tests/test_repair_candidate.py"
ALLOWED_ROOTS: Final = frozenset(
    {"chat", "kernel", "openshell", "skills", "payments", "evals", "tools", "tests"}
)
ALLOWED_SUFFIXES: Final = frozenset({".py"})
_PATH_SEGMENT = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]*")
_SHA40 = re.compile(r"[0-9a-fA-F]{40}")
_REPOSITORY = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,99}/[A-Za-z0-9_.-]{1,100}")
_REF = re.compile(r"[A-Za-z0-9._/-]{1,255}")
_BIDI_CONTROLS: Final = frozenset(
    {0x061C, 0x200E, 0x200F, *range(0x202A, 0x202F), *range(0x2066, 0x206A)}
)

Result = namedtuple("Result", "patch_name metadata_name patch_bytes metadata summary")


class CandidateRejected(Exception):
    def __init__(self, reason: str, detail: str = "") -> None:
        super().__init__(reason)
        self.reason = reason
        self.detail = detail


@dataclasses.dataclass(frozen=True)
class Limits:
    max_files: int = 12
    max_changed_lines: int = 300
    max_patch_bytes: int = 128 * 1024
    max_file_bytes: int = 64 * 1024
    max_lines_per_file: int = 2000
    max_line_length: int = 4000
    max_path_length: int = 200
    max_git_output: int = 512 * 1024
    git_timeout_seconds: int = 60


def reject(reason: str, detail: str = "") -> CandidateRejected:
    return CandidateRejected(reason, detail)


def escape(text: str, limit: int = 300) -> str:
    return text.encode("unicode_escape").decode("ascii")[:limit]


def check_path(path: str, limits: Limits) -> None:
    if not path:
        raise reject("path-empty")
    if len(path) > limits.max_path_length:
        raise reject("path-too-long", escape(path))
    if (
        "\\" in path
        or "\x00" in path
        or path.startswith(("/", "-"))
        or any(ord(char) < 0x20 or ord(char) == 0x7F for char in path)
        or posixpath.normpath(path) != path
    ):
        raise reject("path-unsafe", escape(path))
    segments = path.split("/")
    if any(segment in {"", ".", ".."} for segment in segments):
        raise reject("path-unsafe", escape(path))
    if len(segments) < 2 or segments[0] not in ALLOWED_ROOTS:
        raise reject("path-root", escape(path))
    if not all(_PATH_SEGMENT.fullmatch(segment) for segment in segments):
        raise reject("path-unsafe", escape(path))
    if posixpath.splitext(path)[1] not in ALLOWED_SUFFIXES:
        raise reject("path-suffix", escape(path))
    if path in {VALIDATOR_PATH, VALIDATOR_TEST_PATH}:
        raise reject("path-reserved", escape(path))


def decode_text(data: bytes, label: str, limits: Limits) -> str:
    if len(data) > limits.max_file_bytes:
        raise reject("file-too-large", f"{label}: {len(data)} bytes")
    if b"\x00" in data:
        raise reject("file-binary", label)
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise reject("file-not-utf8", f"{label}: {error.start}") from None
    for char in text:
        codepoint = ord(char)
        if char == "\r":
            raise reject("file-carriage-return", label)
        if char == "\f":
            raise reject("file-form-feed", label)
        if codepoint in _BIDI_CONTROLS:
            raise reject("file-bidi-control", label)
        if (codepoint < 0x20 and char not in "\t\n") or codepoint == 0x7F:
            raise reject("file-control-character", label)
    if text and not text.endswith("\n"):
        raise reject("file-no-final-newline", label)
    if text.count("\n") > limits.max_lines_per_file:
        raise reject("file-too-many-lines", label)
    if max((len(line) for line in text.split("\n")), default=0) > limits.max_line_length:
        raise reject("file-line-too-long", label)
    return text


def lf_lines(text: str) -> list[str]:
    """Split on LF only; Unicode separators stay inside ordinary lines."""
    if not text:
        return []
    return [line + "\n" for line in text.split("\n")[:-1]]


def git_environment() -> dict[str, str]:
    environment = {
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        "LC_ALL": "C", "LANG": "C",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_ATTR_NOSYSTEM": "1", "GIT_TERMINAL_PROMPT": "0",
        "GIT_ASKPASS": "/bin/false", "GIT_PAGER": "cat", "PAGER": "cat",
        "GIT_OPTIONAL_LOCKS": "0",
    }
    for name in ("HOME", "TMPDIR"):
        if os.environ.get(name):
            environment[name] = os.environ[name]
    return environment


def _kill_and_reap(process: subprocess.Popen[bytes]) -> None:
    try:
        process.kill()
    except OSError:
        pass
    process.wait()


def run_git(
    git_dir: Path,
    args: list[str],
    limits: Limits,
    label: str,
    *,
    command: list[str] | None = None,
) -> bytes:
    """Run one read-only command with an absolute deadline and stream caps."""
    if command is None:
        command = [
            "git", "--no-pager", "--git-dir", str(git_dir),
            "-c", "core.hooksPath=" + os.devnull, "-c", "core.fsmonitor=false",
            "-c", "core.autocrlf=false", "-c", "core.pager=cat",
            "-c", "diff.external=", "-c", "credential.helper=",
            "-c", "protocol.allow=never", *args,
        ]
    deadline = time.monotonic() + limits.git_timeout_seconds
    try:
        process = subprocess.Popen(
            command, cwd=git_dir, env=git_environment(),
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, close_fds=True,
        )
    except OSError as error:
        raise reject("git-failed", f"{label}: {escape(str(error))}") from None
    stdout: list[bytes] = []
    stderr: list[bytes] = []
    buffers = {"stdout": stdout, "stderr": stderr}
    total = 0
    selector = selectors.DefaultSelector()
    assert process.stdout is not None and process.stderr is not None
    try:
        for name, pipe in (("stdout", process.stdout), ("stderr", process.stderr)):
            os.set_blocking(pipe.fileno(), False)
            # Carry the typed pipe in `data`: `key.fileobj` is only a
            # file-descriptor-like object to the type checker.
            selector.register(pipe, selectors.EVENT_READ, (name, pipe))
        while selector.get_map():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                _kill_and_reap(process)
                raise reject("git-timeout", label)
            events = selector.select(remaining)
            if not events:
                _kill_and_reap(process)
                raise reject("git-timeout", label)
            for key, _ in events:
                name, pipe = key.data
                chunk = os.read(pipe.fileno(), 65536)
                if not chunk:
                    selector.unregister(pipe)
                    pipe.close()
                    continue
                total += len(chunk)
                if total > limits.max_git_output:
                    _kill_and_reap(process)
                    raise reject("git-output-too-large", label)
                buffers[name].append(chunk)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            _kill_and_reap(process)
            raise reject("git-timeout", label)
        try:
            returncode = process.wait(timeout=remaining)
        except subprocess.TimeoutExpired:
            _kill_and_reap(process)
            raise reject("git-timeout", label) from None
    finally:
        selector.close()
        for pipe in (process.stdout, process.stderr):
            if pipe is not None and not pipe.closed:
                pipe.close()
    error_bytes = b"".join(stderr)
    if returncode != 0:
        first = error_bytes.decode("utf-8", "replace").strip().splitlines()[:1]
        raise reject("git-failed", f"{label}: exit {returncode}: {escape(first[0] if first else '')}")
    return b"".join(stdout)


def resolve_tree(git_dir: Path, commit: str, limits: Limits, label: str) -> str:
    output = run_git(git_dir, ["rev-parse", "--verify", f"{commit}^{{tree}}"], limits, label)
    tree = output.decode("ascii", "replace").strip()
    if not _SHA40.fullmatch(tree):
        raise reject("git-failed", f"{label}: not a tree")
    return tree.lower()


def read_blob(git_dir: Path, object_id: str, limits: Limits, label: str) -> bytes:
    if not _SHA40.fullmatch(object_id):
        raise reject("git-failed", f"{label}: bad object id")
    try:
        size = int(run_git(git_dir, ["cat-file", "-s", object_id], limits, label))
    except ValueError:
        raise reject("git-failed", f"{label}: size is not a number") from None
    if size > limits.max_file_bytes:
        raise reject("file-too-large", f"{label}: {size} bytes")
    data = run_git(git_dir, ["cat-file", "blob", object_id], limits, label)
    if len(data) != size:
        raise reject("git-failed", f"{label}: size changed while reading")
    return data


def collect_changes(git_dir: Path, base_tree: str, candidate_tree: str, limits: Limits) -> list[dict]:
    raw = run_git(
        git_dir,
        ["diff-tree", "-r", "-z", "--raw", "--no-commit-id", "--no-renames",
         base_tree, candidate_tree],
        limits, "diff-tree",
    )
    fields = raw.split(b"\x00")
    entries: list[tuple[str, str, str, str, str, str]] = []
    index = 0
    while index < len(fields):
        header = fields[index]
        index += 1
        if not header:
            continue
        if not header.startswith(b":") or index >= len(fields):
            raise reject("raw-malformed", "header or path missing")
        path_bytes = fields[index]
        index += 1
        parts = header[1:].split(b" ")
        if len(parts) != 5:
            raise reject("raw-malformed", "expected five header fields")
        try:
            old_mode, new_mode, old_blob, new_blob, status = (p.decode("ascii") for p in parts)
            path = path_bytes.decode("utf-8")
        except UnicodeDecodeError:
            raise reject("raw-malformed", "path is not UTF-8") from None
        entries.append((old_mode, new_mode, old_blob, new_blob, status, path))
    if not entries:
        raise reject("no-changes", "the trees are identical")
    if len(entries) > limits.max_files:
        raise reject("too-many-files", f"{len(entries)} > {limits.max_files}")

    seen: dict[str, str] = {}
    for *_, path in entries:
        check_path(path, limits)
        folded = path.casefold()
        if folded in seen:
            raise reject("path-case-collision", f"{escape(path)} / {escape(seen[folded])}")
        seen[folded] = path

    changes: list[dict] = []
    total_lines = total_patch_bytes = 0
    for old_mode, new_mode, old_blob, new_blob, status, path in sorted(entries, key=lambda e: e[5]):
        if status == "A":
            raise reject("change-added", escape(path))
        if status == "D":
            raise reject("change-deleted", escape(path))
        if status != "M":
            raise reject("change-unsupported", f"{escape(path)}: {escape(status)}")
        if old_mode != "100644" or new_mode != "100644":
            reason = "mode-changed" if {old_mode, new_mode} <= {"100644", "100755"} else "mode-unsupported"
            raise reject(reason, f"{escape(path)}: {old_mode} -> {new_mode}")
        if old_blob == new_blob:
            raise reject("no-content-change", escape(path))
        base_bytes = read_blob(git_dir, old_blob, limits, f"base:{path}")
        candidate_bytes = read_blob(git_dir, new_blob, limits, f"candidate:{path}")
        old_text = decode_text(base_bytes, f"base:{path}", limits)
        new_text = decode_text(candidate_bytes, f"candidate:{path}", limits)
        if old_text == new_text:
            raise reject("no-content-change", escape(path))
        matcher = difflib.SequenceMatcher(
            None, lf_lines(old_text), lf_lines(new_text)
        )
        added = deleted = 0
        for tag, old_start, old_end, new_start, new_end in matcher.get_opcodes():
            added += (new_end - new_start) if tag in {"insert", "replace"} else 0
            deleted += (old_end - old_start) if tag in {"delete", "replace"} else 0
        total_lines += added + deleted
        if total_lines > limits.max_changed_lines:
            raise reject("too-many-changed-lines", f"{total_lines} > {limits.max_changed_lines}")
        body = "".join(difflib.unified_diff(
            lf_lines(old_text), lf_lines(new_text),
            fromfile=f"a/{path}", tofile=f"b/{path}", n=3, lineterm="\n",
        ))
        patch = f"diff --git a/{path} b/{path}\nindex {old_blob}..{new_blob} 100644\n{body}"
        total_patch_bytes += len(patch.encode("utf-8"))
        if total_patch_bytes > limits.max_patch_bytes:
            raise reject("patch-too-large", f"{total_patch_bytes} > {limits.max_patch_bytes}")
        changes.append({
            "path": path, "old_mode": old_mode, "new_mode": new_mode,
            "base_blob": old_blob.lower(), "candidate_blob": new_blob.lower(),
            "base_sha256": hashlib.sha256(base_bytes).hexdigest(),
            "candidate_sha256": hashlib.sha256(candidate_bytes).hexdigest(),
            "added_lines": added, "deleted_lines": deleted,
            "bytes": len(candidate_bytes), "patch": patch,
        })
    return changes


def write_artifacts(output_dir: Path, patch_name: str, patch_bytes: bytes,
                    metadata_name: str, metadata: dict) -> None:
    temporary: list[Path] = []
    written: list[Path] = []
    try:
        for name, payload in ((patch_name, patch_bytes),
                              (metadata_name, json.dumps(metadata, indent=2, sort_keys=True).encode() + b"\n")):
            handle, temp_name = tempfile.mkstemp(prefix=f".{name}.", suffix=".tmp", dir=output_dir)
            temporary.append(Path(temp_name))
            with os.fdopen(handle, "wb") as stream:
                stream.write(payload)
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(temp_name, output_dir / name)
            temporary.remove(Path(temp_name))
            written.append(output_dir / name)
    except OSError as error:
        for path in (*temporary, *written):
            try:
                path.unlink()
            except OSError:
                pass
        raise reject("output-write-failed", escape(str(error.strerror or error))) from None


def validate_candidate(*, git_dir: Path, base_sha: str, candidate_sha: str,
                       repository: str, pull_request: int, base_ref: str,
                       candidate_ref: str, workflow_sha: str | None,
                       output_dir: Path, limits: Limits | None = None) -> Result:
    limits = limits or Limits()
    if not _REPOSITORY.fullmatch(repository):
        raise reject("bad-repository", "expected owner/name")
    for value, reason in ((base_sha, "bad-base-sha"), (candidate_sha, "bad-candidate-sha")):
        if not _SHA40.fullmatch(value):
            raise reject(reason, "expected 40 hex characters")
    for value, reason in ((base_ref, "bad-base-ref"), (candidate_ref, "bad-candidate-ref")):
        if (not _REF.fullmatch(value) or ".." in value or value.startswith(("-", "/"))
                or value.endswith("/") or "//" in value):
            raise reject(reason, "")
    if pull_request < 1:
        raise reject("bad-pull-request", str(pull_request))
    if workflow_sha is not None and not _SHA40.fullmatch(workflow_sha):
        raise reject("bad-workflow-sha", "expected 40 hex characters")
    base_sha, candidate_sha = base_sha.lower(), candidate_sha.lower()
    git_dir = git_dir.resolve()
    if not git_dir.is_dir():
        raise reject("git-dir-missing", escape(str(git_dir)))
    if output_dir.is_symlink():
        raise reject("output-dir-symlink", escape(str(output_dir)))
    if not output_dir.is_dir():
        raise reject("output-dir-missing", escape(str(output_dir)))
    if os.path.commonpath([os.path.realpath(output_dir), os.path.realpath(git_dir)]) == os.path.realpath(git_dir):
        raise reject("output-dir-inside-git-dir", escape(str(output_dir)))
    if base_sha == candidate_sha:
        raise reject("candidate-equals-base", "the candidate is the base commit")

    base_tree = resolve_tree(git_dir, base_sha, limits, "base")
    candidate_tree = resolve_tree(git_dir, candidate_sha, limits, "candidate")
    if base_tree == candidate_tree:
        raise reject("no-changes", "the candidate tree equals the base tree")
    parents = run_git(git_dir, ["rev-list", "--parents", "-n", "1", candidate_sha],
                      limits, "rev-list").decode("ascii", "replace").split()
    if parents != [candidate_sha, base_sha]:
        raise reject("candidate-parent", " ".join(escape(f, 41) for f in parents[:4]))

    changes = collect_changes(git_dir, base_tree, candidate_tree, limits)
    patch_bytes = "".join(change["patch"] for change in changes).encode("utf-8")
    if not patch_bytes:
        raise reject("no-changes", "the change set produced an empty patch")
    if len(patch_bytes) > limits.max_patch_bytes:
        raise reject("patch-too-large", f"{len(patch_bytes)} > {limits.max_patch_bytes}")

    stem = f"repair-candidate-pr{pull_request}-{base_sha[:12]}-{candidate_sha[:12]}"
    patch_name, metadata_name = f"{stem}.patch", f"{stem}.json"
    metadata = {
        "schema_version": SCHEMA_VERSION,
        "validator": {"path": VALIDATOR_PATH,
                      "sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest()},
        "repository": repository, "pull_request": pull_request,
        "base": {"sha": base_sha, "tree": base_tree, "ref": base_ref},
        "candidate": {"sha": candidate_sha, "tree": candidate_tree, "ref": candidate_ref},
        "workflow_sha": workflow_sha,
        "validated_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "limits": dataclasses.asdict(limits),
        "totals": {"files": len(changes),
                   "added_lines": sum(c["added_lines"] for c in changes),
                   "deleted_lines": sum(c["deleted_lines"] for c in changes),
                   "patch_bytes": len(patch_bytes)},
        "patch": {"filename": patch_name, "sha256": hashlib.sha256(patch_bytes).hexdigest(),
                  "bytes": len(patch_bytes)},
        "files": [{key: value for key, value in change.items() if key != "patch"} for change in changes],
    }
    write_artifacts(output_dir, patch_name, patch_bytes, metadata_name, metadata)
    summary = {
        "status": "validated", "patch": patch_name, "metadata": metadata_name,
        "base_sha": base_sha, "candidate_sha": candidate_sha,
        "pull_request": pull_request, "files": len(changes),
        "changed_lines": sum(c["added_lines"] + c["deleted_lines"] for c in changes),
        "patch_bytes": len(patch_bytes),
    }
    return Result(patch_name, metadata_name, patch_bytes, metadata, summary)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Validate a human-prepared repair candidate and emit a patch artifact."
    )
    parser.add_argument("--git-dir", type=Path, required=True)
    parser.add_argument("--base-sha", required=True)
    parser.add_argument("--candidate-sha", required=True)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--pull-request", type=int, required=True)
    parser.add_argument("--base-ref", required=True)
    parser.add_argument("--candidate-ref", required=True)
    parser.add_argument("--workflow-sha", default=None)
    parser.add_argument("--output-dir", type=Path, required=True)
    arguments = parser.parse_args(argv)
    try:
        result = validate_candidate(
            git_dir=arguments.git_dir, base_sha=arguments.base_sha,
            candidate_sha=arguments.candidate_sha, repository=arguments.repository,
            pull_request=arguments.pull_request, base_ref=arguments.base_ref,
            candidate_ref=arguments.candidate_ref, workflow_sha=arguments.workflow_sha,
            output_dir=arguments.output_dir,
        )
    except CandidateRejected as rejection:
        detail = f": {escape(rejection.detail)}" if rejection.detail else ""
        print(f"rejected: {rejection.reason}{detail}", file=sys.stderr)
        return 2
    print(json.dumps(result.summary, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
