"""The private qualification marker at the dedicated Local launch boundary.

Only the FD-0-controlled :mod:`chat.local_serve` entrypoint reads
``KELP_QUALIFICATION_TEXT_LIMITS`` from its own process environment. The value
is never copied into the composed server mapping, the config frame, a kernel
setting, a log line, or the Hosted entrypoint. These tests exercise that seam
with real ``AF_UNIX`` socketpairs and the existing compositional doubles; the
real ``ChatService`` flag itself is covered by
``test_qualification_history_limits.py``.
"""

from __future__ import annotations

import json
import socket
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

import chat.server as server_module
from chat.local_channel import (
    CONFIG_MAX_BYTES,
    STATUS_MAX_BYTES,
    ProtocolError,
    read_frame,
    write_frame,
)
from chat.server import ConfigError, ServerConfig, build_app

NONCE = "0123456789abcdef0123456789abcdef"
AUTH = "qualification-local-auth-token-0123456789"
API_KEY = "qualification-local-provider-key-0123456789"
CSRF = "qualification-local-csrf-token"
SESSION = "qualification-local-session-secret"
BASE_URL = "http://127.0.0.1:9/v1"
MARKER = "KELP_QUALIFICATION_TEXT_LIMITS"
QUALIFICATION_ALIAS = "kelp-qualification-text-limits"


class _NoopProvider:
    """A provider that must never stream in these composition tests."""

    async def stream(self, request: Any) -> Any:
        raise AssertionError("no turn should run")
        yield  # pragma: no cover - makes this an async generator


def _server_env(root: Path, **overrides: str) -> dict[str, str]:
    env = {
        "KELP_PROVIDER_API_KEY": API_KEY,
        "KELP_PROVIDER_BASE_URL": BASE_URL,
        "KELP_PRIMARY_MODEL": "test-model",
        "KELP_AUTH_TOKEN": AUTH,
        "KELP_CSRF_TOKEN": CSRF,
        "KELP_SESSION_SECRET": SESSION,
        "KELP_DB_PATH": str(root / "db" / "chat.db"),
        "KELP_ARTIFACT_DIR": str(root / "artifacts"),
        "KELP_AUDIT_DIR": str(root / "audit"),
        "KELP_USAGE_DIR": str(root / "usage"),
        "KELP_WORKSPACE_ROOT": str(root / "workspace"),
        "KELP_HOST": "127.0.0.1",
        "KELP_PORT": "0",
        "KELP_SCHEDULER_ENABLED": "0",
        "KELP_CREDENTIALS_ENABLED": "0",
    }
    env.update(overrides)
    return env


def _assert_no_state(config: ServerConfig) -> None:
    for path in (
        config.db_path.parent,
        config.db_path,
        config.db_path.with_name(config.db_path.name + ".lock"),
        config.artifact_dir,
        config.audit_dir,
        config.usage_dir,
        config.workspace_root,
    ):
        assert not path.exists(), f"startup validation created {path}"


def _config_payload() -> bytes:
    payload = {
        "v": 1,
        "type": "config",
        "nonce": NONCE,
        "secrets": {
            "KELP_AUTH_TOKEN": AUTH,
            "KELP_PROVIDER_API_KEY": API_KEY,
            "KELP_CSRF_TOKEN": CSRF,
            "KELP_SESSION_SECRET": SESSION,
        },
    }
    return json.dumps(payload, separators=(",", ":")).encode("utf-8")


class _RecordedServe:
    """The server seam: record the composed call and signal readiness once."""

    def __init__(self) -> None:
        self.calls: list[dict[str, Any]] = []

    def __call__(
        self,
        config: object,
        *,
        provider: object = None,
        environ: Any = None,
        local_only: bool = False,
        on_listening: Any = None,
        stop_event: object = None,
        **kwargs: Any,
    ) -> int:
        assert local_only is True
        assert on_listening is not None
        self.calls.append(
            {
                "config": config,
                "provider": provider,
                "environ": environ,
                "local_only": local_only,
                "qualification_history_limits": kwargs.get(
                    "qualification_history_limits", False
                ),
            }
        )
        on_listening("127.0.0.1", 4567, object())
        return 0


class _ForbiddenServe:
    def __call__(self, *_args: object, **_kwargs: object) -> int:
        raise AssertionError("serve must not run")


def _run_local_entry(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    serve_double: Any,
    *,
    model: str = "test-model",
) -> tuple[int, dict[str, Any] | None, bool, Path]:
    """Run the private ``_run`` over a real socketpair with a composed double."""

    import chat.local_serve as local_serve

    state = tmp_path / "state"
    monkeypatch.setenv("KELP_LOCAL_STATE_DIR", str(state))
    monkeypatch.setenv("KELP_PROVIDER_BASE_URL", BASE_URL)
    monkeypatch.setenv("KELP_PRIMARY_MODEL", model)
    for name in (
        "KELP_AUTH_TOKEN",
        "KELP_PROVIDER_API_KEY",
        "KELP_CSRF_TOKEN",
        "KELP_SESSION_SECRET",
        "KELP_PLUGINS_ALLOW_UNPINNED",
    ):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(server_module, "serve", serve_double)

    parent, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    status: dict[str, Any] | None = None
    second = False
    try:
        write_frame(
            parent,
            _config_payload(),
            max_bytes=CONFIG_MAX_BYTES,
            deadline=5.0,
        )
        code = local_serve._run(child)
        if parent.fileno() >= 0:
            try:
                status = json.loads(
                    read_frame(
                        parent,
                        max_bytes=STATUS_MAX_BYTES,
                        deadline=5.0,
                    )
                )
            except ProtocolError:
                status = None
            try:
                read_frame(parent, max_bytes=STATUS_MAX_BYTES, deadline=2.0)
                second = True
            except ProtocolError:
                second = False
    finally:
        if parent.fileno() >= 0:
            parent.close()
    return code, status, second, state


def test_unset_marker_is_ordinary_even_with_a_qualification_shaped_model_alias(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.delenv(MARKER, raising=False)
    serve = _RecordedServe()

    code, status, second, _state = _run_local_entry(
        monkeypatch,
        tmp_path,
        serve,
        model=QUALIFICATION_ALIAS,
    )

    assert code == 0
    assert status == {
        "v": 1,
        "type": "ready",
        "nonce": NONCE,
        "host": "127.0.0.1",
        "port": 4567,
    }
    assert second is False
    assert len(serve.calls) == 1
    call = serve.calls[0]
    assert call["qualification_history_limits"] is False
    assert call["local_only"] is True
    # The alias is still composed as the ordinary model setting.
    assert call["environ"]["KELP_PRIMARY_MODEL"] == QUALIFICATION_ALIAS
    assert MARKER not in call["environ"]


def test_exact_marker_opts_in_without_crossing_the_composed_mapping(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.setenv(MARKER, "1")
    serve = _RecordedServe()

    code, status, second, _state = _run_local_entry(monkeypatch, tmp_path, serve)

    assert code == 0
    assert status is not None
    assert status["type"] == "ready"
    assert second is False
    assert len(serve.calls) == 1
    call = serve.calls[0]
    assert call["qualification_history_limits"] is True
    # The dedicated adapter reads the marker from its own process environment;
    # it is not a server setting and must not appear in the composed mapping.
    assert MARKER not in call["environ"]
    assert "KELP_PRIMARY_MODEL" in call["environ"]


@pytest.mark.parametrize(
    "marker_value",
    ["", "0", "2", "true", "1 ", " 1", "01", "1\n", "yes", "1.0"],
)
def test_malformed_marker_is_a_fixed_invalid_config_before_any_state(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    marker_value: str,
) -> None:
    monkeypatch.setenv(MARKER, marker_value)
    serve = _ForbiddenServe()

    code, status, second, state = _run_local_entry(monkeypatch, tmp_path, serve)

    assert code == 2
    assert status == {
        "v": 1,
        "type": "error",
        "nonce": NONCE,
        "code": "invalid_config",
    }
    assert second is False
    # The exact frame is fixed copy: the raw marker is nowhere in it.
    assert set(status) == {"v", "type", "nonce", "code"}
    # ``serve`` never runs, so no listener exists and no state was created.
    assert not state.exists()


def test_hosted_build_rejects_the_flag_before_any_state_or_provider(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    env = _server_env(tmp_path)
    config = ServerConfig.from_env(env)

    def forbidden(*_args: object, **_kwargs: object) -> Any:
        raise AssertionError("no provider or service may be constructed")

    monkeypatch.setattr(server_module, "build_provider", forbidden)
    monkeypatch.setattr(server_module, "ChatService", forbidden)

    with pytest.raises(ConfigError) as raised:
        build_app(config, environ=env, qualification_history_limits=True)

    assert raised.value.code == "invalid_config"
    assert raised.value.exit_code == 2
    _assert_no_state(config)


def test_build_app_ignores_the_marker_in_its_supplied_mapping(
    tmp_path: Path,
) -> None:
    env = _server_env(tmp_path)
    env[MARKER] = "1"
    config = ServerConfig.from_env(env)

    app = build_app(
        config,
        provider=_NoopProvider(),
        environ=env,
        local_only=True,
    )
    try:
        # A mapping value is ambient configuration, never the private marker.
        assert app.service._qualification_history_limits is False
    finally:
        app.close()


def test_explicit_flag_reaches_the_real_local_chat_service(tmp_path: Path) -> None:
    env = _server_env(tmp_path)
    config = ServerConfig.from_env(env)

    app = build_app(
        config,
        provider=_NoopProvider(),
        environ=env,
        local_only=True,
        qualification_history_limits=True,
    )
    try:
        assert app.service._qualification_history_limits is True
    finally:
        app.close()


def test_hosted_entrypoint_never_passes_the_marker(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    env = _server_env(tmp_path)
    env[MARKER] = "1"
    captured: dict[str, Any] = {}

    def fake_serve(config: object, *, environ: Any = None, **kwargs: Any) -> int:
        captured["environ"] = environ
        captured["kwargs"] = kwargs
        return 0

    monkeypatch.setattr(server_module, "serve", fake_serve)

    code = server_module.main([], env=env)

    assert code == 0
    assert captured["kwargs"].get("qualification_history_limits", False) is False


def test_serve_forwards_the_explicit_flag_without_reading_the_marker(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    observed: list[bool] = []

    class FakeApp:
        api = object()

        def close(self) -> None:
            pass

    class FakeServer:
        server_address = ("127.0.0.1", 4567)
        daemon_threads = False

        def serve_forever(self, poll_interval: float = 0.5) -> None:
            pass

        def server_close(self) -> None:
            pass

    def fake_build_app(
        config: object,
        *,
        provider: object = None,
        environ: Any = None,
        local_only: bool = False,
        qualification_history_limits: bool = False,
    ) -> FakeApp:
        observed.append(qualification_history_limits)
        return FakeApp()

    def fake_make_server(
        api: object,
        host: str,
        port: int,
        *,
        local_only: bool = False,
    ) -> FakeServer:
        return FakeServer()

    monkeypatch.setenv(MARKER, "1")
    monkeypatch.setattr(server_module, "build_app", fake_build_app)
    monkeypatch.setattr(server_module, "make_server", fake_make_server)
    monkeypatch.setattr(
        server_module, "_install_stop_handlers", lambda *args, **kwargs: {}
    )
    config = SimpleNamespace(host="127.0.0.1", port=0)

    def hook(*_args: object) -> None:
        return None

    assert (
        server_module.serve(
            config,
            environ={},
            local_only=True,
            qualification_history_limits=True,
            on_listening=hook,
        )
        == 0
    )
    # An ambient marker alone does not enable it: only the adapter's explicit
    # keyword reaches the build.
    assert (
        server_module.serve(
            config,
            environ={},
            local_only=True,
            on_listening=hook,
        )
        == 0
    )
    assert observed == [True, False]
