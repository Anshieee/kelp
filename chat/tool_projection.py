"""Typed, recipient-specific projections for tool observations.

A tool result is not one payload. Three consumers see it, each with a different
trust boundary:

* the provider continuation transcript (model-facing, leaves the process);
* the owner event/read model (persisted, streamed, later projected to a share);
* the cards and sources derived from that read model.

This module is the single seam that curates a raw executor envelope for each
recipient *before* any JSON serialization. Only fields declared for a shipped
built-in tool are copied, so an unexpected nested key, an exception object, a
cycle, or an unknown tool's arbitrary output cannot reach a sink. The registry
and executor keep the raw approved arguments and the full result internally;
the loop hands those to this projector.

The metadata below mirrors the shipped manifests in ``skills/builtin`` and the
display shapes consumed by :mod:`chat.cards` and the desktop card contract. A
new built-in tool must be added here deliberately; until then it is treated as
unknown and its output becomes inert.

Error envelopes use a closed, non-data vocabulary: a code survives only when it
is one of the fixed service/card tokens in :data:`chat.cards.ERROR_COPY`, one of
the fixed skill-runtime tokens in :data:`skills.errors.ERROR_CODES`, or the
``tool_timeout`` token pinned by the tool-call telemetry test. Any other value,
however plausible it looks, collapses to ``tool_error``. Message text is always
the fixed card copy (except the one docs refusal sentence the card contract
pins); a raw ``field``, ``details``, or handler message is never copied.

Caps are a deliberate minimalism tradeoff. A field that a shipped manifest
declares bounded uses the manifest maximum (for example ``github.write``'s
20,000-character pull-request body), so a legal value is not silently shortened.
Fields the manifest leaves unbounded (``docs.answer``'s answer, GitHub file
contents and issue/PR bodies) use the smaller constants below: the provider and
the owner read model only need enough context to continue and to render a card.
A whole envelope over :data:`MAX_ARGUMENT_BYTES` / :data:`MAX_RESULT_BYTES`
collapses to an inert marker (``{}`` or ``{"ok": ...}``) rather than being cut
mid-JSON, because a partial file list, body, or answer would misstate what the
model asked for or what ran.

Inputs are classified by exact type (``type(value) is dict`` / ``str`` / ``int``
/ ``bool`` / ``list``), never ``isinstance``: a subclass can run arbitrary code
on ``get``, ``__getitem__``, ``__bool__``, slicing or formatting, and none of
those protocols may run while curating data that is about to be discarded. Known
strings are capped *before* scrubbing, and the cut is moved back to the start of
any known value that would otherwise be split, so a bounded prefix never retains
part of a secret. This is known-value scrubbing only: arbitrary secret detection
is not claimed here. Projection is trusted internal code and its input contract
is read-only; the loop validates what it returns.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from typing import Any, Mapping, Sequence, Union

from skills.errors import ERROR_CODES as SKILL_ERROR_CODES

from .artifacts import HANDLE_RE
from .cards import ERROR_COPY, error_copy

__all__ = [
    "KNOWN_ERROR_CODES",
    "MAX_ARGUMENT_BYTES",
    "MAX_FIELD_CHARS",
    "MAX_ITEMS",
    "MAX_RESULT_BYTES",
    "ToolProjection",
]

#: Per-string cap before a projected value is written anywhere.
MAX_FIELD_CHARS = 2000
#: Per-array cap before a projected list is written anywhere.
MAX_ITEMS = 50
#: Caps on the serialized UTF-8 size of one projected envelope. A projection
#: that does not fit collapses to an inert marker instead of being truncated
#: mid-JSON, which would hand a provider an invalid tool message.
MAX_RESULT_BYTES = 20_000
#: Large enough for the largest single legal argument value (a 20,000-character
#: ``github.write`` body plus its scalar fields and a single small file).
#: ``kernel.loop.MAX_TOOL_CONTENT_CHARS`` is kept at the same value so the
#: provider echo of those curated arguments is not collapsed after curation.
MAX_ARGUMENT_BYTES = 24 * 1024

#: The closed vocabulary an executor envelope's ``error.code`` may use. It is
#: built from fixed, code-owned tables only; no regex or shape check is a
#: substitute. ``tool_timeout`` is included because the pinned tool-call
#: telemetry test asserts that code survives to the log and audit field.
KNOWN_ERROR_CODES: frozenset[str] = frozenset(
    set(ERROR_COPY) | set(SKILL_ERROR_CODES) | {"tool_timeout"}
)

_REDACTED = "[redacted]"
_MISSING = object()

#: Largest integer a schema ``integer`` field may carry: binary64-exact, which
#: is what every card and protocol consumer can represent. Anything larger is
#: dropped, not clamped.
_MAX_PLAIN_INT = 2**53 - 1
#: A tool call cannot legitimately outlive its turn's wall budget, and the card
#: stores milliseconds in an integer field; anything past a day is not a duration
#: this build measured.
_MAX_DURATION_MS = 86_400_000
#: Longest artifact reference this build emits (``artifact:`` + 128 token chars).
_DOC_KINDS = ("pdf", "csv")

#: Fixed user-facing copy retained for the one built-in refusal the tool card
#: test pins. It is copied from ``skills.builtin.docs_answer.handler``; the
#: projection test imports the handler constant so drift is caught.
_DOCS_ARTIFACT_UNAVAILABLE = "The attached file is no longer on disk."


@dataclass(frozen=True)
class _Scalar:
    kind: str  # string | integer | boolean | enum
    max_chars: int = MAX_FIELD_CHARS
    choices: tuple[str, ...] = ()


@dataclass(frozen=True)
class _List:
    item: "_Spec"
    max_items: int = MAX_ITEMS


@dataclass(frozen=True)
class _Object:
    fields: Mapping[str, "_Spec"]


_Spec = Union[_Scalar, _List, _Object]


def _string(max_chars: int = MAX_FIELD_CHARS) -> _Scalar:
    return _Scalar("string", max_chars=max_chars)


def _integer() -> _Scalar:
    return _Scalar("integer")


def _boolean() -> _Scalar:
    return _Scalar("boolean")


def _enum(*choices: str) -> _Scalar:
    return _Scalar("enum", choices=tuple(choices))


def _list(item: _Spec, max_items: int = MAX_ITEMS) -> _List:
    return _List(item, max_items=max_items)


def _object(fields: Mapping[str, _Spec]) -> _Object:
    return _Object(fields)


# -- built-in metadata -----------------------------------------------------

_WEB_RESULT = _object(
    {
        "title": _string(200),
        "url": _string(500),
        "snippet": _string(400),
        "published_at": _string(64),
    }
)

_WEB_OUTPUT = _object(
    {
        "query": _string(),
        "backend": _string(),
        "results": _list(_WEB_RESULT, 10),
    }
)

_DOC_CITATION = _object({"locator": _string(120), "text": _string(1000)})

_DOC_ARTIFACT = _object(
    {
        "handle": _string(400),
        "kind": _enum("pdf", "csv"),
        "mime": _string(120),
        "pages": _integer(),
        "rows": _integer(),
    }
)

_DOCS_OWNER_OUTPUT = _object(
    {
        "answer": _string(4000),
        "artifact": _DOC_ARTIFACT,
        "citations": _list(_DOC_CITATION, 10),
    }
)

#: The provider needs the answer and citations to continue the conversation;
#: the opaque artifact handle only authorizes the owner's card and is omitted.
_DOCS_PROVIDER_OUTPUT = _object(
    {
        "answer": _string(4000),
        "citations": _list(_DOC_CITATION, 10),
    }
)

_GITHUB_REPO = _object(
    {
        "full_name": _string(200),
        "description": _string(500),
        "default_branch": _string(200),
        "private": _boolean(),
        "html_url": _string(500),
        "open_issues_count": _integer(),
    }
)

_GITHUB_ISSUE = _object(
    {
        "number": _integer(),
        "title": _string(300),
        "state": _enum("open", "closed"),
        "html_url": _string(500),
        "labels": _list(_string(64), 20),
        "body": _string(1000),
    }
)

_GITHUB_PULL = _object(
    {
        "number": _integer(),
        "title": _string(300),
        "state": _enum("open", "closed"),
        "merged": _boolean(),
        "html_url": _string(500),
        "head": _string(200),
        "base": _string(200),
        "body": _string(1000),
    }
)

_GITHUB_FILE = _object(
    {
        "path": _string(400),
        "ref": _string(200),
        "content": _string(2000),
        "encoding": _enum("utf-8", "base64"),
        "size": _integer(),
    }
)

_GITHUB_READ_OUTPUT = _object(
    {
        "kind": _enum("repo", "issue", "pull_request", "file"),
        "repo": _GITHUB_REPO,
        "issue": _GITHUB_ISSUE,
        "pull_request": _GITHUB_PULL,
        "file": _GITHUB_FILE,
    }
)

_GITHUB_WRITE_PULL = _object(
    {
        "number": _integer(),
        "url": _string(),
        "state": _enum("open"),
    }
)

_GITHUB_WRITE_OUTPUT = _object(
    {
        "repo": _string(),
        "branch": _string(),
        "commit_sha": _string(40),
        "pull_request": _GITHUB_WRITE_PULL,
    }
)

_SCHEDULE_OUTPUT = _object(
    {
        "task_id": _string(),
        "status": _enum("scheduled"),
        "next_run_at": _string(120),
    }
)

_SCHEDULE_ARGS = _object(
    {
        "title": _string(120),
        "prompt": _string(2000),
        "schedule": _object({"kind": _enum("cron"), "expr": _string(120)}),
        "timezone": _string(64),
        "start_at": _string(120),
        "end_at": _string(120),
    }
)

_GITHUB_WRITE_ARGS = _object(
    {
        "repo": _string(200),
        "base": _string(200),
        "branch": _string(200),
        "title": _string(256),
        # The manifest's maximum, not the generic field cap: a legal long PR
        # body must reach the owner card and the provider unchanged.
        "body": _string(20_000),
        "files": _list(
            _object({"path": _string(400), "content": _string(1024)}), 20
        ),
    }
)


@dataclass(frozen=True)
class _Tool:
    arguments: _Object
    output: _Object
    provider_output: _Object


BUILTIN_TOOLS: Mapping[str, _Tool] = {
    "web.search": _Tool(
        arguments=_object(
            {
                "query": _string(400),
                "max_results": _integer(),
                "freshness": _enum("day", "week", "month", "year"),
            }
        ),
        output=_WEB_OUTPUT,
        provider_output=_WEB_OUTPUT,
    ),
    "docs.answer": _Tool(
        arguments=_object(
            {
                "artifact": _string(400),
                "kind": _enum("pdf", "csv"),
                "question": _string(1000),
                "max_rows": _integer(),
            }
        ),
        output=_DOCS_OWNER_OUTPUT,
        provider_output=_DOCS_PROVIDER_OUTPUT,
    ),
    "github.read": _Tool(
        arguments=_object(
            {
                "kind": _enum("repo", "issue", "pull_request", "file"),
                "repo": _string(200),
                "number": _integer(),
                "path": _string(400),
                "ref": _string(200),
            }
        ),
        output=_GITHUB_READ_OUTPUT,
        provider_output=_GITHUB_READ_OUTPUT,
    ),
    "github.write": _Tool(
        arguments=_GITHUB_WRITE_ARGS,
        output=_GITHUB_WRITE_OUTPUT,
        provider_output=_GITHUB_WRITE_OUTPUT,
    ),
    "schedule.create": _Tool(
        arguments=_SCHEDULE_ARGS,
        output=_SCHEDULE_OUTPUT,
        provider_output=_SCHEDULE_OUTPUT,
    ),
}


def _serialized_size(value: Any) -> int:
    """UTF-8 size of a projected value; callers pass only JSON-native data."""

    text = json.dumps(
        value, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False
    )
    return len(text.encode("utf-8"))


def _safe_code(value: Any) -> str:
    """A code from :data:`KNOWN_ERROR_CODES`, else the fixed ``tool_error``.

    Membership, not shape, is the check: ``totally_made_up_code`` is a valid
    identifier but still not something this build emits, so it must not cross
    into the provider transcript, the owner read model, or the telemetry field
    derived from it.
    """

    if type(value) is str and value in KNOWN_ERROR_CODES:
        return value
    return "tool_error"


class ToolProjection:
    """Curates one raw tool envelope for each recipient.

    ``secrets`` is the known-value scrubber: every copied string is capped and
    then redacted before it leaves this object. Callers cannot add fields at
    runtime; the only inputs are the fixed metadata above and the raw values.

    The input contract is read-only. The loop hands over the approved arguments
    and the raw executor result by reference, so this class must not mutate
    them; it only reads exact-type containers and fixed schema keys.
    """

    def __init__(
        self,
        *,
        secrets: Sequence[str] = (),
        tools: Mapping[str, _Tool] | None = None,
    ):
        self._secrets = tuple(
            dict.fromkeys(
                value
                for value in secrets
                if type(value) is str and len(value) >= 4
            )
        )
        self._tools = dict(tools if tools is not None else BUILTIN_TOOLS)

    # -- public recipients -------------------------------------------------

    def event_arguments(
        self, name: str, arguments: Mapping[str, Any] | None
    ) -> dict[str, Any]:
        """Arguments the owner event/read model may persist and display."""

        return self._arguments(name, arguments)

    def provider_arguments(
        self, name: str, arguments: Mapping[str, Any] | None
    ) -> dict[str, Any]:
        """Arguments echoed back to the provider in the assistant tool call."""

        return self._arguments(name, arguments)

    def event_result(
        self, name: str, result: Mapping[str, Any] | None
    ) -> Mapping[str, Any] | None:
        """Envelope for the durable owner event, cards, and sources."""

        if result is None:
            return None
        if type(result) is not dict:
            return {"ok": False}
        ok = _ok(result)
        tool = self._tools.get(name) if type(name) is str else None
        if tool is None:
            # Unknown tool or metadata: disclose nothing but the outcome.
            return {"ok": ok}
        envelope: dict[str, Any] = {"ok": ok, "skill": name, "tool": name}
        duration = result.get("duration_ms")
        if type(duration) is int and 0 <= duration <= _MAX_DURATION_MS:
            envelope["duration_ms"] = duration
        if ok:
            output = self._project(tool.output, result.get("output"))
            if output is not _MISSING:
                envelope["output"] = output
        else:
            # Reuse the fixed error shape without re-entering the public seam
            # method: the loop calls that once for the owner error facet, and a
            # result envelope must not make a projector count twice.
            error = self._event_error(name, result.get("error"))
            if error is not None:
                envelope["error"] = error
        return _bounded_envelope(envelope, MAX_RESULT_BYTES)

    def provider_result(
        self,
        name: str,
        result: Mapping[str, Any] | None,
        *,
        request: Mapping[str, Any] | None = None,
    ) -> Mapping[str, Any] | None:
        """Envelope for the provider continuation tool message.

        ``request`` is the exact approved argument object of the call that
        produced ``result``. A ``docs.answer`` success is bound to it: unless the
        settled ``(handle, kind)`` is exactly the one the call asked for, the
        provider receives the fixed absence instead of an answer, so a custom
        executor cannot forge excerpts for another artifact into the
        continuation. The registry row and the current thread/tenant scope remain
        the owner-side authority; this check only proves the result describes the
        request.
        """

        if result is None:
            return None
        if type(result) is not dict:
            return {"ok": False}
        ok = _ok(result)
        tool = self._tools.get(name) if type(name) is str else None
        if tool is None:
            return {"ok": ok}
        if ok and name == "docs.answer":
            expected = _docs_reference(request)
            if expected is None or expected != _docs_settled(result):
                return {"ok": False, "error": {"code": "artifact_not_found"}}
        envelope: dict[str, Any] = {"ok": ok}
        if ok:
            output = self._project(tool.provider_output, result.get("output"))
            if output is not _MISSING:
                envelope["output"] = output
        else:
            error = self._provider_error(result.get("error"))
            if error is not None:
                envelope["error"] = error
        return _bounded_envelope(envelope, MAX_RESULT_BYTES)

    def event_error(
        self, name: str, error: Mapping[str, Any] | None
    ) -> dict[str, Any] | None:
        """Fixed owner-facing error: closed-vocabulary code, fixed copy.

        Only booleans from the raw envelope are copied besides the code. A raw
        ``field`` pointer, ``details`` mapping, or handler message never
        survives, because any of them can carry a path, a payload fragment, or
        unbounded data into a durable event.
        """

        return self._event_error(name, error)

    def _event_error(
        self, name: str, error: Mapping[str, Any] | None
    ) -> dict[str, Any] | None:
        if type(error) is not dict:
            return None
        code = _safe_code(error.get("code"))
        projected: dict[str, Any] = {
            "code": code,
            "message": self._fixed_message(name, code, error.get("message")),
        }
        for flag in ("retryable", "user_fixable"):
            value = error.get(flag)
            if type(value) is bool:
                projected[flag] = value
        return projected

    def _provider_error(
        self, error: Mapping[str, Any] | None
    ) -> dict[str, Any] | None:
        """Model-facing error: a closed-vocabulary code and retryability.

        Private because it is not part of the loop's recipient seam: the loop
        calls :meth:`provider_result`, which embeds this projection. It stays a
        separate method so the two recipient shapes cannot drift.
        """

        if type(error) is not dict:
            return None
        projected: dict[str, Any] = {"code": _safe_code(error.get("code"))}
        retryable = error.get("retryable")
        if type(retryable) is bool:
            projected["retryable"] = retryable
        return projected

    # -- internals ---------------------------------------------------------

    def _arguments(
        self, name: str, arguments: Mapping[str, Any] | None
    ) -> dict[str, Any]:
        if type(arguments) is not dict or type(name) is not str:
            return {}
        tool = self._tools.get(name)
        if tool is None:
            return {}
        projected = self._project(tool.arguments, arguments)
        if projected is _MISSING:
            return {}
        if type(projected) is not dict:
            return {}  # pragma: no cover - the metadata root is an object
        if _serialized_size(projected) > MAX_ARGUMENT_BYTES:
            # A partial argument object could change meaning (for example, a
            # truncated file list); send the inert empty object instead.
            return {}
        return projected

    def _fixed_message(self, name: str, code: str, raw: Any) -> str:
        if (
            name == "docs.answer"
            and code == "handler_error"
            and type(raw) is str
            and raw == _DOCS_ARTIFACT_UNAVAILABLE
        ):
            return _DOCS_ARTIFACT_UNAVAILABLE
        return error_copy(code)

    def _scrub(self, value: str) -> str:
        for secret in self._secrets:
            value = value.replace(secret, _REDACTED)
        return value

    def _capped(self, value: str, limit: int) -> str:
        """Bound a string before scrubbing it, without splitting a known value.

        Scrubbing an unbounded string costs time proportional to its whole
        length, and a naive prefix could keep the first half of a known value.
        The cut is therefore taken first and moved back whenever it would land
        inside an occurrence of one of the configured values; the resulting
        bounded prefix either contains a whole value (redacted below) or none of
        it.
        """

        if len(value) > limit:
            value = value[: self._safe_cut(value, limit)]
        scrubbed = self._scrub(value)
        if len(scrubbed) <= limit:
            return scrubbed
        # ``[redacted]`` is longer than the shortest scrubbed value, so the
        # replacement can push the result past the cap. Cutting it again is safe:
        # no original character after the first ``limit`` is retained.
        return scrubbed[:limit]

    def _safe_cut(self, value: str, limit: int) -> int:
        cut = limit
        for secret in self._secrets:
            tail = max(0, limit - len(secret) + 1)
            # Only a window around the cut can hold an occurrence that crosses
            # it; scanning the window keeps this bounded by the value length.
            window = value[tail : limit + len(secret)]
            index = window.find(secret)
            while index != -1:
                start = tail + index
                if start < limit < start + len(secret):
                    cut = min(cut, start)
                index = window.find(secret, index + 1)
        return cut

    def _project(self, spec: _Spec, value: Any) -> Any:
        if isinstance(spec, _Scalar):
            if spec.kind == "string":
                if type(value) is not str:
                    return _MISSING
                return self._capped(value, spec.max_chars)
            if spec.kind == "integer":
                if type(value) is not int:
                    return _MISSING
                if -_MAX_PLAIN_INT <= value <= _MAX_PLAIN_INT:
                    return value
                return _MISSING
            if spec.kind == "boolean":
                return value if type(value) is bool else _MISSING
            if spec.kind == "enum":
                if type(value) is str and value in spec.choices:
                    return value
                return _MISSING
            return _MISSING

        if isinstance(spec, _List):
            if type(value) is not list:
                return _MISSING
            projected_items: list[Any] = []
            for item in value[: spec.max_items]:
                item_value = self._project(spec.item, item)
                if item_value is not _MISSING:
                    projected_items.append(item_value)
            return projected_items

        if isinstance(spec, _Object):
            if type(value) is not dict:
                return _MISSING
            projected_fields: dict[str, Any] = {}
            for key, field_spec in spec.fields.items():
                if key not in value:
                    continue
                field_value = self._project(field_spec, value[key])
                if field_value is not _MISSING:
                    projected_fields[key] = field_value
            return projected_fields

        return _MISSING  # pragma: no cover - fixed metadata only


def _ok(result: dict[str, Any]) -> bool:
    """Absent ``ok`` keeps legacy success; a present non-bool is failure."""

    return result.get("ok", True) is True


def _reference(value: Any) -> tuple[str, str] | None:
    """``(handle, kind)`` from an exact artifact reference, or ``None``."""

    if type(value) is not dict:
        return None
    handle = value.get("handle")
    kind = value.get("kind")
    if type(handle) is not str or HANDLE_RE.fullmatch(handle) is None:
        return None
    if type(kind) is not str or kind not in _DOC_KINDS:
        return None
    return handle, kind


def _docs_reference(request: Mapping[str, Any] | None) -> tuple[str, str] | None:
    """The reference a ``docs.answer`` call asked for, from its arguments."""

    if type(request) is not dict:
        return None
    return _reference({"handle": request.get("artifact"), "kind": request.get("kind")})


def _docs_settled(result: dict[str, Any]) -> tuple[str, str] | None:
    """The reference a settled ``docs.answer`` envelope claims, if exact."""

    output = result.get("output")
    if type(output) is not dict:
        return None
    return _reference(output.get("artifact"))


def _bounded_envelope(
    envelope: Mapping[str, Any], limit: int
) -> Mapping[str, Any]:
    """Keep the envelope valid JSON and bounded; collapse rather than cut."""

    if _serialized_size(envelope) <= limit:
        return dict(envelope)
    return {"ok": envelope.get("ok") is True, "truncated": True}
