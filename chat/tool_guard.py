"""Bounded pre-approval guard for ``schedule.create`` arguments.

The scheduler's :class:`chat.scheduler.ScheduleStore` can refuse configured
values when the server injects a ``content_guard``, but the direct
``schedule.create`` skill handler builds its own store *without* that guard.
This module closes that gap at the one seam every production registry call
crosses: :class:`kernel.RegistryToolExecutor` receives the raw model arguments,
before the registry validates them, before it asks for approval, and before the
handler can construct its separate store.

Only the four fields the scheduler persists are inspected: ``title``,
``prompt``, ``schedule.expr``, and ``timezone``. Each field is checked in its
raw and ``str.strip()`` form (the cron parser and timezone resolver persist the
trimmed form) and only within the field's existing manifest/scheduler limit.
An oversized guarded field is refused with the same fixed
``invalid_arguments`` envelope rather than handed to an unbounded substring
search. No filesystem, cron, or timezone discovery runs here, and a refusal
carries only the field pointer, never the value, offset, or match source.
"""

from __future__ import annotations

from typing import Any, Callable, Mapping

from kernel import RegistryToolExecutor, ToolCall

from .cards import error_copy
from .scheduler import (
    GUARDED_FIELDS,
    MAX_EXPR_LENGTH,
    MAX_PROMPT_LENGTH,
    MAX_TITLE_LENGTH,
    known_value_fields,
)

__all__ = [
    "GuardedRegistryToolExecutor",
    "MAX_TIMEZONE_LENGTH",
    "SCHEDULE_CREATE_TOOL",
    "schedule_create_denial",
]

SCHEDULE_CREATE_TOOL = "schedule.create"
#: ``chat.scheduler.resolve_timezone`` rejects a name longer than this.
MAX_TIMEZONE_LENGTH = 64

_FIELD_LIMITS: Mapping[str, int] = {
    "title": MAX_TITLE_LENGTH,
    "prompt": MAX_PROMPT_LENGTH,
    "expr": MAX_EXPR_LENGTH,
    "timezone": MAX_TIMEZONE_LENGTH,
}
_GUARDED_POINTERS: Mapping[str, str] = dict(GUARDED_FIELDS)


def _field_value(arguments: Mapping[str, Any], name: str) -> Any:
    """Read one guarded field without validating the surrounding document."""

    if name == "expr":
        schedule = arguments.get("schedule")
        return schedule.get("expr") if type(schedule) is dict else None
    return arguments.get(name)


def _document(values: Mapping[str, Any]) -> dict[str, Any]:
    """The task-document shape :func:`known_value_fields` understands."""

    return {
        "title": values.get("title"),
        "prompt": values.get("prompt"),
        "schedule": {"kind": "cron", "expr": values.get("expr")},
        "timezone": values.get("timezone"),
    }


def _trimmed(value: Any) -> Any:
    return value.strip() if type(value) is str else value


def _denial(field: str) -> dict[str, Any]:
    """The one fixed refusal used for a configured value or an oversize field."""

    return {
        "ok": False,
        "skill": SCHEDULE_CREATE_TOOL,
        "tool": SCHEDULE_CREATE_TOOL,
        "duration_ms": 0,
        "error": {
            "code": "invalid_arguments",
            "message": error_copy("invalid_arguments"),
            "retryable": False,
            "user_fixable": True,
            "field": field,
        },
    }


def schedule_create_denial(
    contains_known_value: Callable[[object], bool],
    arguments: Any,
) -> dict[str, Any] | None:
    """Return a fixed refusal when the call carries a configured value.

    ``arguments`` is the raw model-authored object, so only an exact plain
    ``dict`` is read; anything else is malformed and refused rather than
    delegated. Non-string or absent fields are left to the registry's existing
    schema validation: no configured substring can be hidden in them, and the
    normal validator already returns a bounded ``invalid_arguments`` result.
    """

    if type(arguments) is not dict:
        return _denial("")

    values: dict[str, Any] = {}
    for name, limit in _FIELD_LIMITS.items():
        value = _field_value(arguments, name)
        if type(value) is str and len(value) > limit:
            # Refuse before any substring scan: a model cannot make the guard
            # do work proportional to an unbounded body.
            return _denial(_GUARDED_POINTERS[name])
        values[name] = value

    matched = known_value_fields(contains_known_value, _document(values))
    if matched:
        return _denial(_GUARDED_POINTERS[matched[0]])
    trimmed = {name: _trimmed(value) for name, value in values.items()}
    matched = known_value_fields(contains_known_value, _document(trimmed))
    if matched:
        return _denial(_GUARDED_POINTERS[matched[0]])
    return None


class GuardedRegistryToolExecutor(RegistryToolExecutor):
    """A registry executor that screens ``schedule.create`` before approvals.

    It is a subclass, so ``isinstance(executor, RegistryToolExecutor)`` and the
    inherited approval wait accounting (``_gate`` / ``approval_wait_ms``) stay
    intact. Every other tool is delegated unchanged, and the trusted
    ``tool_executor_factory`` seam is untouched: callers that supply their own
    executor keep it and its approval/redaction behavior.
    """

    def __init__(
        self,
        *args: Any,
        contains_known_value: Callable[[object], bool],
        **kwargs: Any,
    ) -> None:
        super().__init__(*args, **kwargs)
        self._contains_known_value = contains_known_value

    async def execute(self, call: ToolCall) -> Mapping[str, Any]:
        if call.name == SCHEDULE_CREATE_TOOL:
            denial = schedule_create_denial(
                self._contains_known_value, call.arguments
            )
            if denial is not None:
                return denial
        return await super().execute(call)
