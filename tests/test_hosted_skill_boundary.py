"""The private, first-party Hosted skill boundary.

Hosted composition (``build_app`` / ``serve`` and ``main --check``) may load
only the release-owned built-in skill tree shipped next to the package. It may
not read a writable skill root, discover a plugin package, or offer an
approval-gated install. These tests use synthetic paths as sentinels so a
regression fails on the first filesystem read rather than on a later error.

Standalone plugin invocation remains a separate, explicit trusted-in-process
surface covered by ``tests/test_plugins.py``.
"""

from __future__ import annotations

import asyncio
from dataclasses import replace
from pathlib import Path
from typing import Any

import pytest

import chat.server as server
import kernel.loop as loop_module
import skills.loader as loader_module
from chat.server import ConfigError, ServerConfig, build_app
from kernel import RegistryToolExecutor, ToolCall
from skills.loader import DEFAULT_SKILL_ROOT

AUTH = "hosted-boundary-owner-bearer-0123456789"
CSRF = "hosted-boundary-csrf-0123456789"
API_KEY = "hosted-boundary-provider-key-0123456789"
SESSION = "hosted-boundary-session-0123456789"
BASE_URL = "http://127.0.0.1:9/v1"

BUILTIN_NAMES = (
    "docs.answer",
    "github.read",
    "github.write",
    "schedule.create",
    "web.search",
)


class _IdleProvider:
    """A provider that must never be asked to stream in these tests."""

    async def stream(self, request: Any) -> Any:
        raise AssertionError("no turn should run")
        yield  # pragma: no cover - makes this an async generator


def _env(root: Path, **overrides: str) -> dict[str, str]:
    env = {
        "KELP_PROVIDER_API_KEY": API_KEY,
        "KELP_PROVIDER_BASE_URL": BASE_URL,
        "KELP_AUTH_TOKEN": AUTH,
        "KELP_CSRF_TOKEN": CSRF,
        "KELP_SESSION_SECRET": SESSION,
        "KELP_DB_PATH": str(root / "state" / "chat.db"),
        "KELP_ARTIFACT_DIR": str(root / "state" / "artifacts"),
        "KELP_AUDIT_DIR": str(root / "state" / "audit"),
        "KELP_USAGE_DIR": str(root / "state" / "usage"),
        "KELP_WORKSPACE_ROOT": str(root / "state" / "workspace"),
        "KELP_SCHEDULER_ENABLED": "0",
        "KELP_CREDENTIALS_ENABLED": "0",
    }
    env.update(overrides)
    return env


def _assert_no_state(root: Path) -> None:
    assert not (root / "state").exists(), "hosted validation created state"


def _forbid_plugin_discovery(monkeypatch: pytest.MonkeyPatch) -> None:
    """Fail on any plugin-root, lock, or package-discovery read."""

    def forbidden(*_args: Any, **_kwargs: Any) -> Any:
        raise AssertionError("Hosted must not consult the plugin surface")

    for name in (
        "_load_plugins",
        "default_plugin_root",
        "default_plugin_store",
        "read_plugin_lock",
    ):
        monkeypatch.setattr(loader_module, name, forbidden)


def test_hosted_check_accepts_the_explicit_builtin_root_without_plugin_discovery(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    _forbid_plugin_discovery(monkeypatch)
    env = _env(
        tmp_path,
        # Explicitly naming the built-in tree is compatibility, not an override.
        KELP_SKILL_ROOT=str(DEFAULT_SKILL_ROOT),
        KELP_PLUGIN_ROOT=str(tmp_path / "plugins"),
        KELP_PLUGIN_STORE=str(tmp_path / "skill-store"),
        KELP_PLUGINS_ALLOW_UNPINNED="1",
    )

    assert server.main(["--check"], env=env) == 0

    captured = capsys.readouterr()
    assert "kelp: configuration ok" in captured.out
    assert captured.err == ""
    _assert_no_state(tmp_path)
    assert not (tmp_path / "plugins").exists()
    assert not (tmp_path / "skill-store").exists()


def test_hosted_build_loads_only_builtins_and_reload_keeps_plugin_capability_off(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _forbid_plugin_discovery(monkeypatch)
    env = _env(
        tmp_path,
        KELP_PLUGIN_ROOT=str(tmp_path / "plugins"),
        KELP_PLUGIN_STORE=str(tmp_path / "skill-store"),
        KELP_PLUGINS_ALLOW_UNPINNED="1",
    )

    app = build_app(
        ServerConfig.from_env(env),
        provider=_IdleProvider(),
        environ=env,
    )
    try:
        registry = app.service._registry
        assert registry is not None
        assert registry.root == DEFAULT_SKILL_ROOT
        assert registry.names() == BUILTIN_NAMES
        assert registry.allow_plugins is False
        assert registry.plugin_root is None
        assert [tool["function"]["name"] for tool in app.service._tools] == list(
            BUILTIN_NAMES
        )

        # The approved plugin-install path calls ``reload``. It must not turn
        # discovery back on, and it must keep ``plugin_root`` absent.
        reloaded = registry.reload()
        assert reloaded.names() == BUILTIN_NAMES
        assert reloaded.allow_plugins is False
        assert reloaded.plugin_root is None
    finally:
        app.close()

    assert not (tmp_path / "plugins").exists()
    assert not (tmp_path / "skill-store").exists()


def test_hosted_check_and_build_share_one_composition_helper(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[str] = []
    real = server._hosted_skill_registry

    def tracking() -> Any:
        calls.append("load")
        return real()

    monkeypatch.setattr(server, "_hosted_skill_registry", tracking)
    env = _env(tmp_path)

    assert server.main(["--check"], env=env) == 0
    assert calls == ["load"]

    app = build_app(
        ServerConfig.from_env(env),
        provider=_IdleProvider(),
        environ=env,
    )
    try:
        assert calls == ["load", "load"]
    finally:
        app.close()


def test_hosted_non_builtin_skill_root_is_refused_before_state_or_plugin_reads(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    _forbid_plugin_discovery(monkeypatch)
    external = tmp_path / "external-skills"
    env = _env(
        tmp_path,
        KELP_SKILL_ROOT=str(external),
        KELP_PLUGIN_ROOT=str(tmp_path / "plugins"),
        KELP_PLUGIN_STORE=str(tmp_path / "skill-store"),
        KELP_PLUGINS_ALLOW_UNPINNED="1",
    )
    config = ServerConfig.from_env(env)

    assert server.main(["--check"], env=env) == 2
    captured = capsys.readouterr()
    assert captured.err.startswith("kelp: hosted_skill_root_refused:")
    # The refusal is fixed: it never echoes the supplied path.
    assert str(external) not in captured.err
    _assert_no_state(tmp_path)

    with pytest.raises(ConfigError) as raised:
        build_app(config, provider=_IdleProvider(), environ=env)
    assert raised.value.code == "hosted_skill_root_refused"
    assert str(external) not in str(raised.value)
    _assert_no_state(tmp_path)
    assert not external.exists()
    assert not (tmp_path / "plugins").exists()
    assert not (tmp_path / "skill-store").exists()


def test_hosted_skill_root_expansion_failure_is_deferred_and_refused_without_leak(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """The generic parser stores the raw value; Hosted maps expansion failure.

    ``Path.expanduser`` can raise ``RuntimeError`` for an unavailable home
    directory. Raising that from ``ServerConfig.from_env`` would escape the
    ``ServerError`` handler in ``main`` and leak a traceback. The Hosted
    validator must convert it to the same fixed refusal.
    """

    _forbid_plugin_discovery(monkeypatch)
    real_expanduser = Path.expanduser

    def fail_home(self: Path) -> Path:
        if self == Path("~"):
            raise RuntimeError("synthetic home resolution failure")
        return real_expanduser(self)

    monkeypatch.setattr(Path, "expanduser", fail_home)
    env = _env(tmp_path, KELP_SKILL_ROOT="~")

    # Parsing must not resolve the skill root. Local keeps this raw value and
    # never loads it; Hosted owns the refusal.
    config = ServerConfig.from_env(env)
    assert config.skill_root == Path("~")
    _assert_no_state(tmp_path)

    assert server.main(["--check"], env=env) == 2
    captured = capsys.readouterr()
    assert captured.err.startswith("kelp: hosted_skill_root_refused:")
    assert "synthetic home resolution failure" not in captured.err
    assert "~" not in captured.err
    _assert_no_state(tmp_path)

    with pytest.raises(ConfigError) as raised:
        build_app(config, provider=_IdleProvider(), environ=env)
    assert raised.value.code == "hosted_skill_root_refused"
    assert "synthetic home resolution failure" not in str(raised.value)
    _assert_no_state(tmp_path)


def test_hosted_skill_root_resolution_failure_from_env_is_refused_without_leak(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """A synthetic ``Path.resolve`` failure is deferred and fixed at Hosted."""

    _forbid_plugin_discovery(monkeypatch)
    external = tmp_path / "external-skills"
    real_resolve = Path.resolve

    def fail_resolve(self: Path, *args: Any, **kwargs: Any) -> Path:
        if self == external:
            raise OSError("synthetic resolution failure")
        return real_resolve(self, *args, **kwargs)

    monkeypatch.setattr(Path, "resolve", fail_resolve)
    env = _env(tmp_path, KELP_SKILL_ROOT=str(external))

    config = ServerConfig.from_env(env)
    assert config.skill_root == external
    _assert_no_state(tmp_path)

    assert server.main(["--check"], env=env) == 2
    captured = capsys.readouterr()
    assert captured.err.startswith("kelp: hosted_skill_root_refused:")
    assert "synthetic resolution failure" not in captured.err
    assert str(external) not in captured.err
    _assert_no_state(tmp_path)


def test_hosted_replaced_config_resolution_failure_fails_closed_before_state(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A hand-built or ``replace``d config cannot bypass the boundary."""

    config = replace(
        ServerConfig.from_env(_env(tmp_path)),
        skill_root=tmp_path / "replaced-skills",
    )
    real_resolve = Path.resolve

    def fail_resolve(self: Path, *args: Any, **kwargs: Any) -> Path:
        if self == config.skill_root:
            raise RuntimeError("synthetic replaced-resolution failure")
        return real_resolve(self, *args, **kwargs)

    def forbidden(*_args: Any, **_kwargs: Any) -> Any:
        raise AssertionError("a refused root must stop before construction")

    monkeypatch.setattr(Path, "resolve", fail_resolve)
    monkeypatch.setattr(server, "_hosted_skill_registry", forbidden)
    monkeypatch.setattr(server.ServerConfig, "ensure_directories", forbidden)

    with pytest.raises(ConfigError) as raised:
        build_app(config, provider=_IdleProvider(), environ=_env(tmp_path))

    assert raised.value.code == "hosted_skill_root_refused"
    assert "synthetic replaced-resolution failure" not in str(raised.value)
    assert str(config.skill_root) not in str(raised.value)
    _assert_no_state(tmp_path)


def test_hosted_builtin_resolution_failure_fails_closed(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """If the release-owned root cannot be resolved, refuse; never compare None."""

    builtin = tmp_path / "builtin-sentinel"
    config = replace(
        ServerConfig.from_env(_env(tmp_path)),
        skill_root=tmp_path / "configured-sentinel",
    )
    real_resolve = Path.resolve

    def fail_resolve(self: Path, *args: Any, **kwargs: Any) -> Path:
        if self == builtin:
            raise OSError("synthetic builtin-resolution failure")
        return real_resolve(self, *args, **kwargs)

    def forbidden(*_args: Any, **_kwargs: Any) -> Any:
        raise AssertionError("a refused builtin must stop before registry load")

    monkeypatch.setattr(server, "DEFAULT_SKILL_ROOT", builtin)
    monkeypatch.setattr(Path, "resolve", fail_resolve)
    monkeypatch.setattr(server, "_hosted_skill_registry", forbidden)

    with pytest.raises(ConfigError) as raised:
        build_app(config, provider=_IdleProvider(), environ=_env(tmp_path))

    assert raised.value.code == "hosted_skill_root_refused"
    assert "synthetic builtin-resolution failure" not in str(raised.value)
    _assert_no_state(tmp_path)


def test_hosted_unknown_tool_never_reads_the_catalog_or_requests_installation(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _forbid_plugin_discovery(monkeypatch)
    catalog_reads: list[tuple[Any, ...]] = []

    def forbidden_lookup(*args: Any, **_kwargs: Any) -> Any:
        catalog_reads.append(args)
        raise AssertionError("Hosted must not search the plugin catalog")

    def forbidden_install(*_args: Any, **_kwargs: Any) -> Any:
        raise AssertionError("Hosted must not install a plugin")

    # ``kernel.loop`` binds both names at import time, so patch its module.
    monkeypatch.setattr(loop_module, "find_pinned_plugin", forbidden_lookup)
    monkeypatch.setattr(loop_module.skill_cli, "install_registered", forbidden_install)

    env = _env(
        tmp_path,
        KELP_PLUGIN_ROOT=str(tmp_path / "plugins"),
        KELP_PLUGIN_STORE=str(tmp_path / "skill-store"),
        KELP_PLUGINS_ALLOW_UNPINNED="1",
    )
    app = build_app(
        ServerConfig.from_env(env),
        provider=_IdleProvider(),
        environ=env,
    )
    try:
        approvals: list[Any] = []

        async def approve(request: Any) -> bool:
            approvals.append(request)
            return True

        executor = app.service._make_executor(approve)
        assert isinstance(executor, RegistryToolExecutor)
        result = asyncio.run(
            executor.execute(
                ToolCall("hosted-unknown", "plugins.echo", {"text": "external"})
            )
        )

        assert result["ok"] is False
        assert result["error"]["code"] == "unknown_skill"
        assert catalog_reads == []
        assert approvals == []
        assert not (tmp_path / "plugins").exists()
        assert not (tmp_path / "skill-store").exists()
    finally:
        app.close()
