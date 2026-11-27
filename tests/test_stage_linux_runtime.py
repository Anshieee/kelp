"""Contract tests for the offline Linux runtime bundle stager.

The stager is a standalone stdlib tool under ``desktop/tools``.  These tests
drive it through its public CLI so they exercise argument handling, validation,
atomic publication, and the exact manifest byte format together.
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import re
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
TOOL = ROOT / "desktop" / "tools" / "stage_linux_runtime.py"

_SPEC = importlib.util.spec_from_file_location("stage_linux_runtime", TOOL)
assert _SPEC is not None and _SPEC.loader is not None
stage_linux_runtime = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(stage_linux_runtime)

HEX64 = re.compile(r"^[0-9a-f]{64}$")
MANIFEST_REL = Path("brain") / "linux-x86_64" / "runtime-manifest.json"


def _write(path: Path, data: bytes, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    path.chmod(mode)


def _make_runtime(root: Path) -> Path:
    """Create a small already-assembled runtime with the required markers."""
    root.mkdir()
    _write(root / "bin" / "python3.12", b"\x7fELF fake python\n", 0o755)
    _write(root / "lib" / "python3.12" / "os.py", b"print('os')\n", 0o644)
    _write(root / "BUILD", b"fake build metadata\n", 0o644)
    _write(root / "share" / "example" / "data.txt", b"example data\n", 0o644)
    (root / "share" / "empty").mkdir()
    # Normalize every source directory the way a real extraction does.
    for dirpath, _dirnames, _filenames in os.walk(root):
        Path(dirpath).chmod(0o755)
    return root


def _run(source: Path, output: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            sys.executable,
            str(TOOL),
            "--source",
            str(source),
            "--output",
            str(output),
        ],
        capture_output=True,
        text=True,
        check=False,
    )


def _manifest_bytes(output: Path) -> bytes:
    return (output / MANIFEST_REL).read_bytes()


def _stage_ok(source: Path, output: Path) -> tuple[str, bytes]:
    result = _run(source, output)
    assert result.returncode == 0, result.stderr
    assert HEX64.fullmatch(result.stdout.strip()) is not None
    raw = _manifest_bytes(output)
    expected = hashlib.sha256(raw).hexdigest()
    assert result.stdout == expected + "\n"
    assert result.stderr == ""
    return expected, raw


def test_stage_writes_deterministic_manifest_and_copies(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    output = tmp_path / "bundle-stage"

    digest, raw = _stage_ok(source, output)

    assert raw.endswith(b"\n")
    assert raw.count(b"\n") == 1
    manifest = json.loads(raw)
    assert manifest["version"] == 1
    assert manifest["target"] == "linux-x86_64"
    paths = [entry["path"] for entry in manifest["files"]]
    assert paths == sorted(paths)
    assert len(paths) == len(set(paths))
    assert "runtime-manifest.json" not in paths
    assert paths == [
        "BUILD",
        "bin/python3.12",
        "lib/python3.12/os.py",
        "share/example/data.txt",
    ]

    by_path = {entry["path"]: entry for entry in manifest["files"]}
    assert by_path["bin/python3.12"] == {
        "path": "bin/python3.12",
        "size": len(b"\x7fELF fake python\n"),
        "mode": 493,
        "sha256": hashlib.sha256(b"\x7fELF fake python\n").hexdigest(),
    }
    assert by_path["lib/python3.12/os.py"]["mode"] == 420
    assert (
        by_path["lib/python3.12/os.py"]["sha256"]
        == hashlib.sha256(b"print('os')\n").hexdigest()
    )

    staged = output / "brain" / "linux-x86_64"
    assert staged.is_dir()
    assert (staged / "bin" / "python3.12").stat().st_mode & 0o777 == 0o755
    assert (staged / "lib" / "python3.12" / "os.py").stat().st_mode & 0o777 == 0o644
    assert (staged / "share" / "empty").is_dir()
    assert list((staged / "share" / "empty").iterdir()) == []
    assert (staged / "BUILD").read_bytes() == b"fake build metadata\n"
    assert digest not in raw.decode("ascii")


def test_staging_is_deterministic_across_runs_and_sources(tmp_path: Path) -> None:
    first_source = _make_runtime(tmp_path / "source-one")
    second_source = _make_runtime(tmp_path / "source-two")
    first_out = tmp_path / "out-one"
    second_out = tmp_path / "out-two"

    first_digest, first_raw = _stage_ok(first_source, first_out)
    second_digest, second_raw = _stage_ok(second_source, second_out)

    assert first_digest == second_digest
    assert first_raw == second_raw


def test_rejects_symlink_entries_and_leaves_no_output(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    (source / "lib" / "linked.py").symlink_to(source / "lib" / "python3.12" / "os.py")
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert result.stdout == ""
    assert not output.exists()
    assert str(source) not in result.stderr


def test_rejects_special_entries(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    os.mkfifo(source / "share" / "pipe")
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert not output.exists()


@pytest.mark.parametrize("mode", [0o600, 0o664, 0o777, 0o4755])
def test_rejects_unsafe_regular_file_modes(tmp_path: Path, mode: int) -> None:
    source = _make_runtime(tmp_path / "source")
    (source / "BUILD").chmod(mode)
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert result.stdout == ""
    assert not output.exists()


def test_rejects_group_writable_directory(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    (source / "share").chmod(0o775)
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert not output.exists()


@pytest.mark.parametrize("name", ["bad name.txt", "caf\u00e9.txt", "at@sign"])
def test_rejects_paths_outside_ascii_allowlist(tmp_path: Path, name: str) -> None:
    source = _make_runtime(tmp_path / "source")
    _write(source / "share" / name, b"x\n", 0o644)
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert not output.exists()
    assert str(source) not in result.stderr


def test_rejects_paths_deeper_than_64_components(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    deep = source
    for _ in range(65):
        deep = deep / "d"
    _write(deep / "leaf.txt", b"x\n", 0o644)
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert not output.exists()


@pytest.mark.parametrize("missing", ["bin/python3.12", "lib/python3.12/os.py"])
def test_rejects_missing_markers(tmp_path: Path, missing: str) -> None:
    source = _make_runtime(tmp_path / "source")
    (source / missing).unlink()
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert result.stdout == ""
    assert not output.exists()


def test_rejects_marker_with_unexpected_mode(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    (source / "lib" / "python3.12" / "os.py").chmod(0o755)
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert not output.exists()


def test_rejects_existing_output_and_keeps_it_unchanged(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    output = tmp_path / "bundle-stage"
    output.mkdir()
    sentinel = output / "keep.txt"
    sentinel.write_text("keep\n", encoding="utf-8")

    result = _run(source, output)

    assert result.returncode != 0
    assert sentinel.read_text(encoding="utf-8") == "keep\n"


def test_rejects_preexisting_manifest_without_overwriting(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    output = tmp_path / "bundle-stage"
    manifest = output / MANIFEST_REL
    manifest.parent.mkdir(parents=True)
    manifest.write_text('{"version":1}\n', encoding="utf-8")

    result = _run(source, output)

    assert result.returncode != 0
    assert manifest.read_text(encoding="utf-8") == '{"version":1}\n'


def test_rejects_source_manifest(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    _write(source / "runtime-manifest.json", b"{}\n", 0o644)
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert not output.exists()


def test_rejects_output_inside_source(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    output = source / "bundle-stage"

    result = _run(source, output)

    assert result.returncode != 0
    assert not output.exists()


def test_rejects_relative_paths(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    result = subprocess.run(
        [
            sys.executable,
            str(TOOL),
            "--source",
            "source",
            "--output",
            str(tmp_path / "bundle-stage"),
        ],
        capture_output=True,
        text=True,
        cwd=tmp_path,
        check=False,
    )

    assert result.returncode != 0
    assert not (tmp_path / "bundle-stage").exists()
    assert str(source) not in result.stderr


def test_cleans_temporary_stage_when_copy_fails(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    source = _make_runtime(tmp_path / "source")
    output = tmp_path / "bundle-stage"
    original_copy = stage_linux_runtime._copy_regular
    calls = 0

    def fail_on_second_copy(*args: object, **kwargs: object) -> tuple[int, str]:
        nonlocal calls
        calls += 1
        if calls == 2:
            raise stage_linux_runtime.StageError("injected copy failure")
        return original_copy(*args, **kwargs)

    monkeypatch.setattr(stage_linux_runtime, "_copy_regular", fail_on_second_copy)

    with pytest.raises(stage_linux_runtime.StageError):
        stage_linux_runtime.stage(source, output)

    assert not output.exists()
    assert not [
        path for path in tmp_path.iterdir() if path.name.startswith(".bundle-stage-")
    ]


def test_fails_closed_when_renameat2_is_unavailable(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    source = _make_runtime(tmp_path / "source")
    output = tmp_path / "bundle-stage"

    class LibcWithoutRenameat2:
        pass

    monkeypatch.setattr(
        stage_linux_runtime.ctypes,
        "CDLL",
        lambda *args, **kwargs: LibcWithoutRenameat2(),
    )

    with pytest.raises(stage_linux_runtime.StageError, match="renameat2"):
        stage_linux_runtime.stage(source, output)

    assert not output.exists()
    assert not [
        path for path in tmp_path.iterdir() if path.name.startswith(".bundle-stage-")
    ]


def test_scan_enumerates_a_flat_directory_only_up_to_the_entry_cap(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    source = tmp_path / "source"
    source.mkdir()
    for index in range(20):
        _write(source / f"file-{index:02d}.txt", b"x\n", 0o644)

    real_scandir = os.scandir
    iterators: list[object] = []

    class CountingScandir:
        def __init__(self, path: Path) -> None:
            self._iterator = real_scandir(path)
            self.seen = 0

        def __enter__(self) -> CountingScandir:
            return self

        def __exit__(self, *args: object) -> None:
            self._iterator.close()

        def __iter__(self) -> CountingScandir:
            return self

        def __next__(self) -> os.DirEntry[str]:
            entry = next(self._iterator)
            self.seen += 1
            return entry

    def counting_scandir(path: Path) -> CountingScandir:
        iterator = CountingScandir(path)
        iterators.append(iterator)
        return iterator

    monkeypatch.setattr(stage_linux_runtime.os, "scandir", counting_scandir)
    monkeypatch.setattr(stage_linux_runtime, "MAX_ENTRIES", 3)

    with pytest.raises(stage_linux_runtime.StageError):
        stage_linux_runtime._scan(source)

    assert len(iterators) == 1
    assert isinstance(iterators[0], CountingScandir)
    assert iterators[0].seen == 3


def test_copy_regular_opens_source_with_nofollow_and_nonblock(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    seen: dict[str, int] = {}

    def fake_open(path: object, flags: int, *args: object, **kwargs: object) -> int:
        seen["flags"] = flags
        raise OSError("stop before reading")

    monkeypatch.setattr(stage_linux_runtime.os, "open", fake_open)

    with pytest.raises(stage_linux_runtime.StageError):
        stage_linux_runtime._copy_regular(
            Path("source"),
            Path("destination"),
            None,  # type: ignore[arg-type]
        )

    assert seen["flags"] & os.O_NOFOLLOW
    assert seen["flags"] & os.O_NONBLOCK


def test_stdout_is_only_the_manifest_sha256(tmp_path: Path) -> None:
    source = _make_runtime(tmp_path / "source")
    output = tmp_path / "bundle-stage"

    result = _run(source, output)

    assert result.returncode == 0
    assert result.stdout == hashlib.sha256(_manifest_bytes(output)).hexdigest() + "\n"
    assert HEX64.fullmatch(result.stdout.strip()) is not None
    assert str(source) not in result.stdout
    assert str(output) not in result.stdout


def test_tauri_overlay_only_maps_the_staged_runtime() -> None:
    overlay = json.loads(
        (ROOT / "desktop" / "src-tauri" / "tauri.bundle.linux.json").read_text(
            encoding="utf-8"
        )
    )
    assert overlay == {
        "bundle": {
            "resources": {"bundle-stage/brain/linux-x86_64/": "brain/linux-x86_64/"}
        }
    }

    default = json.loads(
        (ROOT / "desktop" / "src-tauri" / "tauri.conf.json").read_text(encoding="utf-8")
    )
    assert "resources" not in default.get("bundle", {})
