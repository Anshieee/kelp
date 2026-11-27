#!/usr/bin/env python3
"""Stage an assembled Linux brain runtime for the Tauri deb bundler.

The command is deliberately offline and dependency-free.  It validates an
already-extracted, symlink-free runtime, copies regular files into a fresh
bundle-stage tree, and emits a deterministic ``runtime-manifest.json``.  The
manifest's SHA-256 is the only thing written to stdout; diagnostics never
include source paths.
"""

from __future__ import annotations

import argparse
import ctypes
import errno
import hashlib
import json
import os
import re
import shutil
import stat
import sys
import tempfile
from pathlib import Path

TARGET = "linux-x86_64"
MANIFEST_VERSION = 1
MANIFEST_NAME = "runtime-manifest.json"

MAX_PATH_BYTES = 512
MAX_DEPTH = 64
MAX_ENTRIES = 20000
MAX_FILE_BYTES = 128 * 1024 * 1024
MAX_TOTAL_BYTES = 1024 * 1024 * 1024
MAX_MANIFEST_BYTES = 2 * 1024 * 1024

MODE_FILE = 0o644
MODE_EXECUTABLE = 0o755
REQUIRED_FILES = {
    "bin/python3.12": MODE_EXECUTABLE,
    "lib/python3.12/os.py": MODE_FILE,
}

_NAME = re.compile(r"[A-Za-z0-9_.+-]+\Z")
_READ_CHUNK = 1024 * 1024


class StageError(Exception):
    """A deterministic staging failure suitable for a fixed CLI diagnostic."""


def _check_relative_path(relative: str) -> str:
    try:
        encoded = relative.encode("ascii")
    except UnicodeEncodeError:
        raise StageError("source contains a non-ASCII path") from None
    if not encoded or len(encoded) > MAX_PATH_BYTES:
        raise StageError("source contains an oversized path")
    parts = relative.split("/")
    if len(parts) > MAX_DEPTH:
        raise StageError("source contains an overly deep path")
    for part in parts:
        if part in ("", ".", "..") or _NAME.fullmatch(part) is None:
            raise StageError("source contains an unsupported path")
    return relative


def _check_directory_mode(mode: int) -> None:
    if mode & 0o7000:
        raise StageError("source contains a directory with unsafe permissions")
    if mode & 0o022:
        raise StageError("source contains a group- or world-writable directory")
    if mode & 0o500 != 0o500:
        raise StageError("source contains an unreadable directory")


def _check_regular_mode(mode: int) -> None:
    if mode not in (MODE_FILE, MODE_EXECUTABLE):
        raise StageError("source contains a regular file with unsafe permissions")


def _scan(source: Path) -> tuple[list[tuple[str, os.stat_result]], list[str], int]:
    files: list[tuple[str, os.stat_result]] = []
    directories: list[str] = []
    total_bytes = 0
    entry_count = 0

    def visit(directory: Path, prefix: str) -> None:
        nonlocal total_bytes, entry_count
        try:
            with os.scandir(directory) as iterator:
                for entry in iterator:
                    # Reserve one directory entry for the generated manifest
                    # before allocating anything for this entry.
                    if entry_count + 1 >= MAX_ENTRIES:
                        raise StageError(
                            "source contains too many files or directories"
                        )

                    relative = f"{prefix}/{entry.name}" if prefix else entry.name
                    _check_relative_path(relative)
                    try:
                        info = entry.stat(follow_symlinks=False)
                    except OSError:
                        raise StageError(
                            "could not inspect the source runtime"
                        ) from None
                    if stat.S_ISLNK(info.st_mode):
                        raise StageError("source contains a symbolic link")
                    if stat.S_ISDIR(info.st_mode):
                        mode = stat.S_IMODE(info.st_mode)
                        _check_directory_mode(mode)
                        directories.append(relative)
                        entry_count += 1
                    elif stat.S_ISREG(info.st_mode):
                        mode = stat.S_IMODE(info.st_mode)
                        _check_regular_mode(mode)
                        if info.st_size > MAX_FILE_BYTES:
                            raise StageError("source contains an oversized file")
                        total_bytes += info.st_size
                        if total_bytes > MAX_TOTAL_BYTES:
                            raise StageError("source runtime is too large")
                        files.append((relative, info))
                        entry_count += 1
                    else:
                        raise StageError("source contains a special file")

                    if stat.S_ISDIR(info.st_mode):
                        visit(directory / entry.name, relative)
        except OSError:
            raise StageError("could not read the source runtime") from None

    visit(source, "")
    return files, directories, total_bytes


def _write_all(fd: int, data: bytes) -> None:
    view = memoryview(data)
    while view:
        written = os.write(fd, view)
        if written <= 0:
            raise OSError("short write")
        view = view[written:]


def _copy_regular(
    source: Path, destination: Path, expected: os.stat_result
) -> tuple[int, str]:
    flags = (
        os.O_RDONLY
        | getattr(os, "O_CLOEXEC", 0)
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_NONBLOCK", 0)
    )
    try:
        source_fd = os.open(source, flags)
    except OSError:
        raise StageError("could not read the source runtime") from None

    try:
        current = os.fstat(source_fd)
        if (
            not stat.S_ISREG(current.st_mode)
            or current.st_size != expected.st_size
            or stat.S_IMODE(current.st_mode) != stat.S_IMODE(expected.st_mode)
        ):
            raise StageError("source changed during staging")

        mode = stat.S_IMODE(expected.st_mode)
        out_flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_CLOEXEC", 0)
        try:
            destination_fd = os.open(destination, out_flags, mode)
        except OSError:
            raise StageError("could not create a staged file") from None

        try:
            os.fchmod(destination_fd, mode)
            digest = hashlib.sha256()
            size = 0
            while True:
                chunk = os.read(source_fd, _READ_CHUNK)
                if not chunk:
                    break
                size += len(chunk)
                if size > MAX_FILE_BYTES:
                    raise StageError("source contains an oversized file")
                digest.update(chunk)
                _write_all(destination_fd, chunk)

            after = os.fstat(source_fd)
            if (
                size != expected.st_size
                or after.st_size != expected.st_size
                or after.st_mtime_ns != expected.st_mtime_ns
            ):
                raise StageError("source changed during staging")
            return size, digest.hexdigest()
        finally:
            os.close(destination_fd)
    finally:
        os.close(source_fd)


def _write_manifest(destination: Path, files: list[dict[str, object]]) -> bytes:
    manifest = {
        "version": MANIFEST_VERSION,
        "target": TARGET,
        "files": files,
    }
    payload = (
        json.dumps(manifest, ensure_ascii=True, separators=(",", ":")) + "\n"
    ).encode("ascii")
    if len(payload) > MAX_MANIFEST_BYTES:
        raise StageError("generated runtime manifest is too large")

    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_CLOEXEC", 0)
    try:
        fd = os.open(destination, flags, MODE_FILE)
    except OSError:
        raise StageError("could not create the runtime manifest") from None
    try:
        os.fchmod(fd, MODE_FILE)
        _write_all(fd, payload)
    finally:
        os.close(fd)
    return payload


def _publish_noreplace(source: Path, destination: Path) -> None:
    """Rename a fully staged tree without ever replacing an existing output."""
    if os.path.lexists(destination):
        raise StageError("output already exists")

    try:
        libc = ctypes.CDLL(None, use_errno=True)
        renameat2 = libc.renameat2
    except (AttributeError, OSError):
        raise StageError("renameat2 with RENAME_NOREPLACE is unavailable") from None

    renameat2.argtypes = [
        ctypes.c_int,
        ctypes.c_char_p,
        ctypes.c_int,
        ctypes.c_char_p,
        ctypes.c_uint,
    ]
    renameat2.restype = ctypes.c_int
    at_fdcwd = -100
    rename_noreplace = 1
    result = renameat2(
        at_fdcwd,
        os.fsencode(source),
        at_fdcwd,
        os.fsencode(destination),
        rename_noreplace,
    )
    if result == 0:
        return
    error = ctypes.get_errno()
    if error == errno.EEXIST:
        raise StageError("output already exists")
    if error in (
        errno.ENOSYS,
        errno.EINVAL,
        getattr(errno, "ENOTSUP", errno.EINVAL),
    ):
        raise StageError("renameat2 with RENAME_NOREPLACE is unavailable")
    raise StageError("could not publish the staged runtime")


def stage(source: os.PathLike[str] | str, output: os.PathLike[str] | str) -> str:
    """Validate ``source``, publish ``output``, and return the manifest SHA-256."""
    source_arg = os.fspath(source)
    output_arg = os.fspath(output)
    if not os.path.isabs(source_arg) or not os.path.isabs(output_arg):
        raise StageError("source and output must be absolute paths")

    source_path = Path(source_arg)
    output_path = Path(output_arg)

    try:
        source_info = os.lstat(source_path)
    except OSError:
        raise StageError("source does not exist") from None
    if stat.S_ISLNK(source_info.st_mode):
        raise StageError("source must not be a symbolic link")
    if not stat.S_ISDIR(source_info.st_mode):
        raise StageError("source must be a directory")
    _check_directory_mode(stat.S_IMODE(source_info.st_mode))

    try:
        source_real = os.path.realpath(source_arg)
        output_real = os.path.realpath(output_arg)
        common = os.path.commonpath([source_real, output_real])
    except (OSError, ValueError):
        raise StageError("could not resolve source or output") from None
    if common == source_real:
        raise StageError("output must not be inside source")

    if os.path.lexists(output_path / "brain" / TARGET / MANIFEST_NAME):
        raise StageError("output already contains a runtime manifest")
    if os.path.lexists(output_path):
        raise StageError("output already exists")
    if os.path.lexists(source_path / MANIFEST_NAME):
        raise StageError("source already contains a runtime manifest")

    files, directories, _total_bytes = _scan(source_path)

    modes = {relative: stat.S_IMODE(info.st_mode) for relative, info in files}
    for relative, expected_mode in REQUIRED_FILES.items():
        if modes.get(relative) != expected_mode:
            raise StageError("source is missing a required runtime file")

    try:
        output_path.parent.mkdir(parents=True, exist_ok=True)
        temporary = Path(
            tempfile.mkdtemp(prefix=".bundle-stage-", dir=output_path.parent)
        )
    except OSError:
        raise StageError("could not create the staging directory") from None

    try:
        os.chmod(temporary, MODE_EXECUTABLE)
        destination_root = temporary / "brain" / TARGET
        (temporary / "brain").mkdir(mode=MODE_EXECUTABLE)
        destination_root.mkdir(mode=MODE_EXECUTABLE)
        os.chmod(temporary / "brain", MODE_EXECUTABLE)
        os.chmod(destination_root, MODE_EXECUTABLE)

        for relative in sorted(directories, key=lambda item: (item.count("/"), item)):
            directory = destination_root / relative
            directory.mkdir(mode=MODE_EXECUTABLE)
            os.chmod(directory, MODE_EXECUTABLE)

        staged_files: list[dict[str, object]] = []
        for relative, expected in sorted(files, key=lambda item: item[0]):
            size, digest = _copy_regular(
                source_path / relative,
                destination_root / relative,
                expected,
            )
            staged_files.append(
                {
                    "path": relative,
                    "size": size,
                    "mode": stat.S_IMODE(expected.st_mode),
                    "sha256": digest,
                }
            )

        payload = _write_manifest(destination_root / MANIFEST_NAME, staged_files)
        digest = hashlib.sha256(payload).hexdigest()
        _publish_noreplace(temporary, output_path)
        return digest
    except BaseException:
        shutil.rmtree(temporary, ignore_errors=True)
        raise


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Stage an assembled Linux brain runtime for Tauri bundling."
    )
    parser.add_argument("--source", required=True)
    parser.add_argument("--output", required=True)
    return parser


def main(argv: list[str] | None = None) -> int:
    arguments = _parser().parse_args(argv)
    try:
        digest = stage(arguments.source, arguments.output)
    except StageError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    except OSError:
        print("error: staging failed", file=sys.stderr)
        return 2
    print(digest)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
