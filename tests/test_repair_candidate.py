"""The repair-candidate validator: static tree policy, atomic output, no writes.

Every case builds a real, throwaway Git repository under ``tmp_path`` and then
validates a bare clone. Nothing here is staged, committed, pushed, fetched, or
sent to a provider, and nothing needs the network.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

from tools import validate_repair_candidate as validator

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github" / "workflows" / "repair-bot.yml"


def _git_env() -> dict[str, str]:
    return {
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        "HOME": os.environ.get("HOME", "/tmp"),
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_AUTHOR_NAME": "Validation Test",
        "GIT_AUTHOR_EMAIL": "validation@example.invalid",
        "GIT_COMMITTER_NAME": "Validation Test",
        "GIT_COMMITTER_EMAIL": "validation@example.invalid",
    }


def git(repo: Path, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args], cwd=repo, env=_git_env(), capture_output=True, text=True, check=check
    )


def head_of(repo: Path) -> str:
    return git(repo, "rev-parse", "HEAD").stdout.strip()


def commit_all(repo: Path, message: str = "candidate") -> str:
    git(repo, "add", "-A")
    git(repo, "commit", "-q", "-m", message)
    return head_of(repo)


@pytest.fixture()
def base_repo(tmp_path: Path) -> Path:
    work = tmp_path / "repo"
    work.mkdir()
    git(work, "init", "-q", "-b", "main")
    for directory in ("chat", "tests", "tools", "docs"):
        (work / directory).mkdir()
    (work / "chat" / "service.py").write_text(
        "def answer() -> str:\n    return 'old'\n", encoding="utf-8"
    )
    (work / "tests" / "test_service.py").write_text(
        "def test_answer() -> None:\n    assert True\n", encoding="utf-8"
    )
    (work / "tools" / "validate_repair_candidate.py").write_text(
        "# reserved validator placeholder\n", encoding="utf-8"
    )
    (work / "chat" / "empty.py").write_text("", encoding="utf-8")
    (work / "chat" / "erase.py").write_text("x = 1\n", encoding="utf-8")
    (work / "docs" / "CI_REPAIR.md").write_text("docs\n", encoding="utf-8")
    git(work, "add", "-A")
    git(work, "commit", "-q", "-m", "base")
    return work


@pytest.fixture()
def output_dir(tmp_path: Path) -> Path:
    directory = tmp_path / "artifact"
    directory.mkdir()
    return directory


def make_store(repo: Path, tmp_path: Path) -> Path:
    store = tmp_path / "store.git"
    git(tmp_path, "clone", "--quiet", "--bare", str(repo), str(store))
    return store


def validate(
    store: Path,
    output_dir: Path,
    *,
    base_sha: str,
    candidate_sha: str,
    limits: validator.Limits | None = None,
    repository: str = "kelp/assistant",
    base_ref: str = "feat/preview",
    candidate_ref: str = "repair/candidate",
) -> validator.Result:
    return validator.validate_candidate(
        git_dir=store,
        base_sha=base_sha,
        candidate_sha=candidate_sha,
        repository=repository,
        pull_request=12,
        base_ref=base_ref,
        candidate_ref=candidate_ref,
        workflow_sha=None,
        output_dir=output_dir,
        limits=limits,
    )


def reject(
    store: Path,
    output_dir: Path,
    *,
    base_sha: str,
    candidate_sha: str,
    limits: validator.Limits | None = None,
    repository: str = "kelp/assistant",
    base_ref: str = "feat/preview",
    candidate_ref: str = "repair/candidate",
) -> validator.CandidateRejected:
    with pytest.raises(validator.CandidateRejected) as rejected:
        validate(
            store,
            output_dir,
            base_sha=base_sha,
            candidate_sha=candidate_sha,
            limits=limits,
            repository=repository,
            base_ref=base_ref,
            candidate_ref=candidate_ref,
        )
    assert list(output_dir.iterdir()) == []
    return rejected.value


def cli_args(store: Path, base: str, candidate: str, output_dir: Path) -> list[str]:
    return [
        "--git-dir", str(store), "--base-sha", base, "--candidate-sha", candidate,
        "--repository", "kelp/assistant", "--pull-request", "12",
        "--base-ref", "feat/preview", "--candidate-ref", "repair/candidate",
        "--output-dir", str(output_dir),
    ]


# ---------------------------------------------------------------- acceptance


def test_accepts_a_tiny_patch_and_binds_both_commits(
    base_repo: Path, output_dir: Path, tmp_path: Path
) -> None:
    base = head_of(base_repo)
    (base_repo / "chat" / "service.py").write_text(
        "def answer() -> str:\n    return 'new'\n", encoding="utf-8"
    )
    candidate = commit_all(base_repo)
    store = make_store(base_repo, tmp_path)

    result = validate(store, output_dir, base_sha=base, candidate_sha=candidate)

    stem = f"repair-candidate-pr12-{base[:12]}-{candidate[:12]}"
    assert result.patch_name == f"{stem}.patch"
    assert sorted(path.name for path in output_dir.iterdir()) == [
        f"{stem}.json",
        f"{stem}.patch",
    ]
    patch = result.patch_bytes.decode("utf-8")
    assert "diff --git a/chat/service.py b/chat/service.py" in patch
    assert "-    return 'old'" in patch and "+    return 'new'" in patch
    metadata = result.metadata
    assert metadata["base"] == {
        "sha": base,
        "tree": git(store, "rev-parse", f"{base}^{{tree}}").stdout.strip(),
        "ref": "feat/preview",
    }
    assert metadata["candidate"] == {
        "sha": candidate,
        "tree": git(store, "rev-parse", f"{candidate}^{{tree}}").stdout.strip(),
        "ref": "repair/candidate",
    }
    assert metadata["totals"]["files"] == 1  # type: ignore[index]
    assert metadata["patch"]["sha256"] == hashlib.sha256(  # type: ignore[index]
        result.patch_bytes
    ).hexdigest()
    assert metadata["validator"]["path"] == validator.VALIDATOR_PATH  # type: ignore[index]
    record = metadata["files"][0]  # type: ignore[index]
    assert record["base_blob"] == git(store, "rev-parse", f"{base}:chat/service.py").stdout.strip()
    assert record["candidate_blob"] == git(
        store, "rev-parse", f"{candidate}:chat/service.py"
    ).stdout.strip()
    assert record["base_sha256"] == hashlib.sha256(
        b"def answer() -> str:\n    return 'old'\n"
    ).hexdigest()
    assert record["candidate_sha256"] == hashlib.sha256(
        b"def answer() -> str:\n    return 'new'\n"
    ).hexdigest()


def test_accepted_patch_applies_to_the_pinned_base(
    base_repo: Path, output_dir: Path, tmp_path: Path
) -> None:
    base = head_of(base_repo)
    new_text = "def answer() -> str:\n    return 'repaired'\n"
    new_test = "def test_answer() -> None:\n    assert 1 == 1\n"
    (base_repo / "chat" / "service.py").write_text(new_text, encoding="utf-8")
    (base_repo / "tests" / "test_service.py").write_text(new_test, encoding="utf-8")
    candidate = commit_all(base_repo)
    store = make_store(base_repo, tmp_path)
    result = validate(store, output_dir, base_sha=base, candidate_sha=candidate)

    clone = tmp_path / "apply"
    git(tmp_path, "clone", "--quiet", str(base_repo), str(clone))
    git(clone, "switch", "--quiet", "--detach", base)
    patch_path = output_dir / result.patch_name
    check = git(clone, "apply", "--check", str(patch_path), check=False)
    assert check.returncode == 0, check.stderr
    assert git(clone, "apply", str(patch_path), check=False).returncode == 0
    assert (clone / "chat" / "service.py").read_text(encoding="utf-8") == new_text
    assert (clone / "tests" / "test_service.py").read_text(encoding="utf-8") == new_test


def test_unicode_line_separators_are_ordinary_bytes_and_patch_applies(
    base_repo: Path, output_dir: Path, tmp_path: Path
) -> None:
    base = head_of(base_repo)
    new_text = "def answer():\n    return 'a\u2028b\u2029c\u0085d'\n"
    (base_repo / "chat" / "service.py").write_text(new_text, encoding="utf-8")
    candidate = commit_all(base_repo)
    store = make_store(base_repo, tmp_path)
    result = validate(store, output_dir, base_sha=base, candidate_sha=candidate)

    assert "\u2028" in result.patch_bytes.decode("utf-8")
    clone = tmp_path / "apply-unicode"
    git(tmp_path, "clone", "--quiet", str(base_repo), str(clone))
    git(clone, "switch", "--quiet", "--detach", base)
    patch_path = output_dir / result.patch_name
    assert git(clone, "apply", "--check", str(patch_path), check=False).returncode == 0
    assert git(clone, "apply", str(patch_path), check=False).returncode == 0
    assert (clone / "chat" / "service.py").read_bytes() == new_text.encode("utf-8")


@pytest.mark.parametrize(
    ("path", "new_bytes"),
    [
        ("chat/empty.py", b"x = 1\n"),
        ("chat/erase.py", b""),
    ],
)
def test_empty_files_are_preserved_and_patch_applies(
    base_repo: Path, output_dir: Path, tmp_path: Path, path: str, new_bytes: bytes
) -> None:
    base = head_of(base_repo)
    (base_repo / path).write_bytes(new_bytes)
    candidate = commit_all(base_repo)
    store = make_store(base_repo, tmp_path)
    result = validate(store, output_dir, base_sha=base, candidate_sha=candidate)

    clone = tmp_path / "apply-empty"
    git(tmp_path, "clone", "--quiet", str(base_repo), str(clone))
    git(clone, "switch", "--quiet", "--detach", base)
    patch_path = output_dir / result.patch_name
    assert git(clone, "apply", "--check", str(patch_path), check=False).returncode == 0
    assert git(clone, "apply", str(patch_path), check=False).returncode == 0
    assert (clone / path).read_bytes() == new_bytes


# ------------------------------------------------- whole-diff rejection


def _outside_root(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("x = 1\n", encoding="utf-8")
    (repo / "docs" / "CI_REPAIR.md").write_text("changed\n", encoding="utf-8")


def _addition(repo: Path) -> None:
    (repo / "chat" / "helper.py").write_text("x = 1\n", encoding="utf-8")


def _deletion(repo: Path) -> None:
    git(repo, "rm", "-q", "tests/test_service.py")


def _rename(repo: Path) -> None:
    git(repo, "mv", "chat/service.py", "chat/aaa.py")


def _exec_mode(repo: Path) -> None:
    target = repo / "chat" / "service.py"
    target.chmod(target.stat().st_mode | 0o100)


def _symlink(repo: Path) -> None:
    target = repo / "chat" / "service.py"
    target.unlink()
    target.symlink_to("service2.py")


def _wrong_parent(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("x = 1\n", encoding="utf-8")
    commit_all(repo, "intermediate")
    (repo / "chat" / "service.py").write_text("x = 2\n", encoding="utf-8")


def _reserved(repo: Path) -> None:
    (repo / "tools" / "validate_repair_candidate.py").write_text("# changed\n", encoding="utf-8")


def _two_files(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("x = 1\n", encoding="utf-8")
    (repo / "tests" / "test_service.py").write_text("x = 2\n", encoding="utf-8")


def _many_lines(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("a\nb\nc\n", encoding="utf-8")


def _big_blob(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("x = 1\n" + "# pad\n" * 100, encoding="utf-8")


def _big_patch(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("x = 1\n" + "# pad\n" * 40, encoding="utf-8")


def _non_utf8(repo: Path) -> None:
    (repo / "chat" / "service.py").write_bytes(b"def answer():\n    return '\xff\xfe'\n")


def _binary(repo: Path) -> None:
    (repo / "chat" / "service.py").write_bytes(b"def answer():\n\x00\x01\n")


def _no_newline(repo: Path) -> None:
    (repo / "chat" / "service.py").write_bytes(b"def answer():\n    return 1")


def _control(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("return '\x1b[31m1'\n", encoding="utf-8")


def _carriage_return(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("x = 1\r\n", encoding="utf-8")


def _form_feed(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("x = 1\n\f\n", encoding="utf-8")


def _bidi(repo: Path) -> None:
    (repo / "chat" / "service.py").write_text("return '\u202e1'\n", encoding="utf-8")


@pytest.mark.parametrize(
    ("prepare", "reason", "limits"),
    [
        pytest.param(_outside_root, "path-root", None, id="outside-root"),
        pytest.param(_addition, "change-added", None, id="addition"),
        pytest.param(_deletion, "change-deleted", None, id="deletion"),
        pytest.param(_rename, "change-added", None, id="rename"),
        pytest.param(_exec_mode, "mode-changed", None, id="exec-mode"),
        pytest.param(_symlink, "change-unsupported", None, id="symlink"),
        pytest.param(_wrong_parent, "candidate-parent", None, id="wrong-parent"),
        pytest.param(_reserved, "path-reserved", None, id="reserved"),
        pytest.param(_two_files, "too-many-files", validator.Limits(max_files=1), id="files"),
        pytest.param(_many_lines, "too-many-changed-lines", validator.Limits(max_changed_lines=1), id="lines"),
        pytest.param(_big_blob, "file-too-large", validator.Limits(max_file_bytes=64), id="blob"),
        pytest.param(_big_patch, "patch-too-large", validator.Limits(max_patch_bytes=32), id="patch"),
        pytest.param(_non_utf8, "file-not-utf8", None, id="non-utf8"),
        pytest.param(_binary, "file-binary", None, id="binary"),
        pytest.param(_no_newline, "file-no-final-newline", None, id="no-newline"),
        pytest.param(_control, "file-control-character", None, id="control"),
        pytest.param(_carriage_return, "file-carriage-return", None, id="cr"),
        pytest.param(_form_feed, "file-form-feed", None, id="ff"),
        pytest.param(_bidi, "file-bidi-control", None, id="bidi"),
    ],
)
def test_rejects_the_whole_candidate(
    base_repo: Path,
    output_dir: Path,
    tmp_path: Path,
    prepare: object,
    reason: str,
    limits: validator.Limits | None,
) -> None:
    base = head_of(base_repo)
    prepare(base_repo)  # type: ignore[operator]
    candidate = commit_all(base_repo)
    store = make_store(base_repo, tmp_path)

    rejection = reject(
        store,
        output_dir,
        base_sha=base,
        candidate_sha=candidate,
        limits=limits,
    )

    assert rejection.reason == reason


def test_rejects_an_empty_candidate_commit(
    base_repo: Path, output_dir: Path, tmp_path: Path
) -> None:
    base = head_of(base_repo)
    git(base_repo, "commit", "-q", "--allow-empty", "-m", "empty")
    candidate = head_of(base_repo)
    store = make_store(base_repo, tmp_path)

    rejection = reject(store, output_dir, base_sha=base, candidate_sha=candidate)

    assert rejection.reason == "no-changes"


def test_rejects_the_base_as_the_candidate(
    base_repo: Path, output_dir: Path, tmp_path: Path
) -> None:
    base = head_of(base_repo)
    store = make_store(base_repo, tmp_path)

    rejection = reject(store, output_dir, base_sha=base, candidate_sha=base)

    assert rejection.reason == "candidate-equals-base"


# ------------------------------------------------------------------ paths


@pytest.mark.parametrize(
    ("path", "reason"),
    [
        ("chat/service.py", None),
        ("tools/validate_repair_candidate.py", "path-reserved"),
        ("tests/test_repair_candidate.py", "path-reserved"),
        (".github/workflows/ci.yml", "path-root"),
        ("docs/CI_REPAIR.md", "path-root"),
        ("README.md", "path-root"),
        ("chat/notes.txt", "path-suffix"),
        ("/etc/passwd", "path-unsafe"),
        ("../outside.py", "path-unsafe"),
        ("chat/../kernel/loop.py", "path-unsafe"),
        ("chat//service.py", "path-unsafe"),
        ("chat/service.py/", "path-unsafe"),
        ("-chat/service.py", "path-unsafe"),
        ("chat/ser vice.py", "path-unsafe"),
        ("chat/ser\\vice.py", "path-unsafe"),
    ],
)
def test_static_path_policy(path: str, reason: str | None) -> None:
    if reason is None:
        validator.check_path(path, validator.Limits())
        return
    with pytest.raises(validator.CandidateRejected) as rejection:
        validator.check_path(path, validator.Limits())
    assert rejection.value.reason == reason


def test_case_colliding_paths_are_rejected(tmp_path: Path, output_dir: Path) -> None:
    work = tmp_path / "repo"
    work.mkdir()
    git(work, "init", "-q", "-b", "main")
    (work / "chat").mkdir()
    (work / "chat" / "Alpha.py").write_text("x = 1\n", encoding="utf-8")
    (work / "chat" / "alpha.py").write_text("x = 2\n", encoding="utf-8")
    git(work, "add", "-A")
    git(work, "commit", "-q", "-m", "base")
    base = head_of(work)
    (work / "chat" / "Alpha.py").write_text("x = 10\n", encoding="utf-8")
    (work / "chat" / "alpha.py").write_text("x = 20\n", encoding="utf-8")
    candidate = commit_all(work)
    store = make_store(work, tmp_path)

    rejection = reject(store, output_dir, base_sha=base, candidate_sha=candidate)

    assert rejection.reason == "path-case-collision"


# ---------------------------------------------------------------- CLI surface


def test_cli_writes_only_the_artifact(
    base_repo: Path, output_dir: Path, tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    base = head_of(base_repo)
    (base_repo / "chat" / "service.py").write_text("x = 1\n", encoding="utf-8")
    candidate = commit_all(base_repo)
    store = make_store(base_repo, tmp_path)
    before = git(base_repo, "status", "--porcelain=v1").stdout

    code = validator.main(cli_args(store, base, candidate, output_dir))

    assert code == 0
    summary = json.loads(capsys.readouterr().out)
    assert summary["status"] == "validated"
    assert summary["candidate_sha"] == candidate
    assert git(base_repo, "status", "--porcelain=v1").stdout == before
    assert len(list(output_dir.iterdir())) == 2


def test_cli_rejection_is_bounded_and_leaves_no_artifact(
    base_repo: Path, output_dir: Path, tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    base = head_of(base_repo)
    _outside_root(base_repo)
    candidate = commit_all(base_repo)
    store = make_store(base_repo, tmp_path)

    code = validator.main(cli_args(store, base, candidate, output_dir))

    stderr = capsys.readouterr().err
    assert code == 2
    assert stderr.startswith("rejected: path-root")
    assert "x = 1" not in stderr
    assert list(output_dir.iterdir()) == []


def test_output_directory_inside_the_store_is_rejected(
    base_repo: Path, tmp_path: Path
) -> None:
    base = head_of(base_repo)
    (base_repo / "chat" / "service.py").write_text("x = 1\n", encoding="utf-8")
    candidate = commit_all(base_repo)
    store = make_store(base_repo, tmp_path)
    inside = store / "artifact"
    inside.mkdir()

    rejection = reject(store, inside, base_sha=base, candidate_sha=candidate)

    assert rejection.reason == "output-dir-inside-git-dir"


def test_inputs_are_validated(base_repo: Path, output_dir: Path, tmp_path: Path) -> None:
    base = head_of(base_repo)
    (base_repo / "chat" / "service.py").write_text("x = 1\n", encoding="utf-8")
    candidate = commit_all(base_repo)
    store = make_store(base_repo, tmp_path)

    for repository in ("nope", "a/b/c", "owner/", "-x/y"):
        assert (
            reject(
                store,
                output_dir,
                base_sha=base,
                candidate_sha=candidate,
                repository=repository,
            ).reason
            == "bad-repository"
        )
    assert (
        reject(
            store, output_dir, base_sha=base, candidate_sha=candidate, base_ref="-bad ref"
        ).reason
        == "bad-base-ref"
    )
    assert (
        reject(
            store,
            output_dir,
            base_sha=base,
            candidate_sha=candidate,
            candidate_ref="../bad",
        ).reason
        == "bad-candidate-ref"
    )
    assert (
        reject(
            store, output_dir, base_sha="0" * 40, candidate_sha="not-a-sha"
        ).reason
        == "bad-candidate-sha"
    )


# --------------------------------------------------------- git subprocess


def test_run_git_enforces_deadline_while_command_is_silent(tmp_path: Path) -> None:
    limits = validator.Limits(git_timeout_seconds=1)
    with pytest.raises(validator.CandidateRejected) as rejected:
        validator.run_git(
            tmp_path,
            [],
            limits,
            "silent",
            command=[sys.executable, "-c", "import time; time.sleep(30)"],
        )
    assert rejected.value.reason == "git-timeout"


@pytest.mark.parametrize("stream", ["stdout", "stderr"])
def test_run_git_caps_each_stream_during_consumption(tmp_path: Path, stream: str) -> None:
    limits = validator.Limits(max_git_output=1024, git_timeout_seconds=5)
    script = f"import sys; sys.{stream}.write('x' * 100000); sys.{stream}.flush()"
    with pytest.raises(validator.CandidateRejected) as rejected:
        validator.run_git(
            tmp_path, [], limits, stream, command=[sys.executable, "-c", script]
        )
    assert rejected.value.reason == "git-output-too-large"


# -------------------------------------------------------------------- workflow


@pytest.fixture(scope="module")
def workflow_text() -> str:
    return WORKFLOW.read_text(encoding="utf-8")


def _step_text(text: str, name: str) -> str:
    start = text.index(f"- name: {name}")
    rest = text[start + len(name) :]
    match = re.search(r"\n      - name: ", rest)
    return rest[: match.start()] if match else rest


def _run_blocks(text: str) -> list[str]:
    lines = text.splitlines()
    blocks: list[str] = []
    index = 0
    while index < len(lines):
        match = re.match(r"^(\s*)run:\s*\|\s*$", lines[index])
        if not match:
            index += 1
            continue
        base = len(match.group(1))
        body: list[str] = []
        index += 1
        while index < len(lines):
            line = lines[index]
            if line.strip() and len(line) - len(line.lstrip()) <= base:
                break
            body.append(line)
            index += 1
        blocks.append(textwrap.dedent("\n".join(body)).strip("\n"))
    return blocks


def test_workflow_is_manual_only(workflow_text: str) -> None:
    assert "\non:\n  workflow_dispatch:\n" in workflow_text
    code = "\n".join(
        line for line in workflow_text.splitlines() if not line.lstrip().startswith("#")
    )
    assert "workflow_run" not in code
    for name in ("pr_number", "expected_head_sha", "candidate_ref"):
        chunk = workflow_text.split(f"\n      {name}:\n", 1)[1]
        block = re.split(r"\n      (?=[A-Za-z0-9_])", chunk, maxsplit=1)[0]
        assert "required: true" in block


def test_workflow_permissions_are_read_only(workflow_text: str) -> None:
    assert "\npermissions:\n  contents: read\n  pull-requests: read\n" in workflow_text


def test_workflow_never_writes_or_calls_a_model(workflow_text: str) -> None:
    code = "\n".join(
        line for line in workflow_text.splitlines() if not line.lstrip().startswith("#")
    )
    for token in (
        "aider", "Aider", "OPENROUTER", "openrouter", "contents: write",
        "pull-requests: write", "actions: write", "git push", "git add ",
        "git commit", "gh auth setup-git", "git stash", "workflow_run", "secrets.",
    ):
        assert token not in code, token


def test_workflow_pins_verified_actions_and_a_fixed_runner(workflow_text: str) -> None:
    assert "runs-on: ubuntu-24.04" in workflow_text
    assert "ubuntu-latest" not in workflow_text
    assert "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1" in workflow_text
    assert "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1  # v7" in workflow_text
    assert "actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02" in workflow_text
    assert (
        "actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02  # v4"
        in workflow_text
    )


def test_only_the_trusted_workflow_commit_is_checked_out(workflow_text: str) -> None:
    checkout = _step_text(workflow_text, "Check out the trusted workflow revision")
    assert workflow_text.count("uses: actions/checkout@") == 1
    assert "ref: ${{ github.workflow_sha }}" in checkout
    assert "persist-credentials: false" in checkout
    assert "path:" not in checkout
    assert "path: candidate" not in workflow_text
    assert "path: trust" not in workflow_text


def test_workflow_verifies_checkout_head_matches_workflow_sha(workflow_text: str) -> None:
    verify = _step_text(
        workflow_text, "Verify the trusted checkout matches the workflow commit"
    )
    assert "WORKFLOW_SHA" in verify
    assert "rev-parse HEAD" in verify
    assert "^[0-9a-f]{40}$" in verify


def test_fetch_uses_a_fresh_bare_store_without_a_token(workflow_text: str) -> None:
    fetch = _step_text(workflow_text, "Fetch both commits into a fresh bare store")
    assert "GH_TOKEN" not in fetch and "GITHUB_TOKEN" not in fetch
    assert "repair-store.git" in fetch
    assert "git init --quiet --bare" in fetch
    assert "--depth=2" in fetch
    assert "https://github.com/$REPOSITORY.git" in fetch


def test_resolution_uses_the_exact_ref_endpoint_and_pins_the_head(
    workflow_text: str,
) -> None:
    resolve = _step_text(
        workflow_text, "Resolve the pull request and candidate branch"
    )
    assert 'head_sha" != "$expected' in resolve
    assert 'git/ref/heads/$candidate_ref' in resolve
    assert "matching-refs" not in resolve
    assert '"$head_repo" != "$REPOSITORY"' in resolve
    assert '"$state" != open' in resolve


def test_validator_runs_isolated_without_credentials(workflow_text: str) -> None:
    validate_step = _step_text(workflow_text, "Validate the candidate trees")
    assert 'python3 -I "$validator"' in validate_step
    assert 'GITHUB_TOKEN: ""' in validate_step
    assert 'GH_TOKEN: ""' in validate_step
    assert "--candidate-sha" in validate_step
    assert "--git-dir" in validate_step


def test_only_the_validated_artifact_is_uploaded(workflow_text: str) -> None:
    upload = _step_text(workflow_text, "Upload the validated patch for human review")
    assert workflow_text.count("uses: actions/upload-artifact@") == 1
    assert "path: ${{ runner.temp }}/repair-artifact" in upload
    assert "if-no-files-found: error" in upload


def test_promotion_uses_pr_ref_exact_sha_and_literal_hash(workflow_text: str) -> None:
    promote = _step_text(workflow_text, "Explain how to review and promote the artifact")
    assert "PATCH_SHA256" in promote
    assert "sha256sum -c -" in promote
    assert "refs/pull/$PR_NUMBER/head" in promote
    assert "rev-parse FETCH_HEAD" in promote
    assert "git apply --check" in promote
    metadata_step = _step_text(workflow_text, "Read the validated artifact hashes")
    assert 'jq -er .patch.sha256' in metadata_step
    assert 'jq -er .patch.filename' in metadata_step


def test_every_run_block_parses_as_bash(workflow_text: str) -> None:
    bash = shutil.which("bash")
    if bash is None:
        pytest.skip("bash is not available")
    for script in _run_blocks(workflow_text):
        completed = subprocess.run(
            [bash, "-n"], input=script, text=True, capture_output=True, check=False
        )
        assert completed.returncode == 0, completed.stderr


def test_validator_imports_no_repository_modules() -> None:
    source = Path(validator.__file__).read_text(encoding="utf-8")
    assert "from tools" not in source
    assert "import tools" not in source
    assert sys.version_info >= (3, 11)
