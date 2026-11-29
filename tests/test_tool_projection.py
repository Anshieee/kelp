"""Typed, recipient-specific projections for tool observations.

The projector is the seam between a tool's raw approved result and every sink
that serializes it: the provider continuation transcript, the owner's durable
read model, and the synthetic card inputs derived from that read model. These
tests use only synthetic payloads and assert on the allow-listed shapes, not on
any real credential or document.
"""

from __future__ import annotations

import json
from typing import Any

from chat.tool_projection import MAX_ARGUMENT_BYTES, MAX_RESULT_BYTES, ToolProjection
from skills.builtin.docs_answer.handler import ARTIFACT_UNAVAILABLE_MESSAGE

SECRET = "synthetic-secret-value-9876"


def size(value: Any) -> int:
    return len(
        json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode(
            "utf-8"
        )
    )


def projection() -> ToolProjection:
    return ToolProjection(secrets=(SECRET,))


# -- arguments -------------------------------------------------------------


def test_web_search_arguments_keep_only_the_declared_fields() -> None:
    arguments = {
        "query": "gpu cloud",
        "max_results": 3,
        "freshness": "week",
        "api_key": SECRET,
        "nested": {"token": SECRET},
    }

    projected = projection().event_arguments("web.search", arguments)

    assert projected == {"query": "gpu cloud", "max_results": 3, "freshness": "week"}


def test_arguments_are_scrubbed_bounded_and_invalid_scalars_are_dropped() -> None:
    arguments = {
        "query": f"find {SECRET} " + "q" * 5000,
        "max_results": True,
        "freshness": "fortnight",
    }

    projected = projection().event_arguments("web.search", arguments)

    assert set(projected) == {"query"}
    assert SECRET not in projected["query"]
    assert len(projected["query"]) <= 400


def test_github_write_arguments_keep_nested_files_without_extra_keys() -> None:
    arguments = {
        "repo": "acme/repo",
        "base": "main",
        "branch": "agent/change",
        "title": "Change",
        "body": "Body",
        "files": [
            {"path": "README.md", "content": "hello", "exec": "rm -rf /"},
            {"path": "src/app.py", "content": "print(1)", "mode": "100644"},
        ],
        "reviewers": ["someone"],
    }

    projected = projection().provider_arguments("github.write", arguments)

    assert set(projected) == {"repo", "base", "branch", "title", "body", "files"}
    assert projected["files"] == [
        {"path": "README.md", "content": "hello"},
        {"path": "src/app.py", "content": "print(1)"},
    ]


def test_large_nested_arguments_fall_back_to_an_empty_object() -> None:
    arguments = {
        "repo": "acme/repo",
        "base": "main",
        "branch": "agent/change",
        "title": "Change",
        "body": "b" * 20_000,
        "files": [{"path": f"f{i}.txt", "content": "c" * 2048} for i in range(20)],
    }

    projected = projection().provider_arguments("github.write", arguments)

    assert size(projected) <= MAX_ARGUMENT_BYTES
    assert projected == {}


def test_manifest_max_pull_request_body_survives_projection() -> None:
    """A legal 20,000-character PR body is data, not a cap casualty.

    The manifest allows ``body`` up to 20,000 characters; the field cap and the
    whole-envelope cap must both accommodate it, on the owner event and in the
    provider echo, or the model's own request would appear different from what
    it emitted.
    """

    body = "b" * 20_000
    arguments = {
        "repo": "acme/repo",
        "base": "main",
        "branch": "agent/change",
        "title": "Long body",
        "body": body,
        "files": [{"path": "README.md", "content": "hi"}],
    }

    owner = projection().event_arguments("github.write", arguments)
    provider = projection().provider_arguments("github.write", arguments)

    assert owner == arguments
    assert provider == arguments
    assert provider["body"] == body
    assert size(provider) <= MAX_ARGUMENT_BYTES


def test_github_read_long_file_content_is_bounded_and_still_valid() -> None:
    """An unbounded manifest field is deliberately capped for the sinks."""

    raw = {
        "ok": True,
        "output": {
            "kind": "file",
            "file": {
                "path": "src/app.py",
                "ref": "main",
                "content": "x" * 10_000,
                "encoding": "utf-8",
                "size": 10_000,
            },
        },
    }

    projected = projection().event_result("github.read", raw)

    assert len(projected["output"]["file"]["content"]) == 2000
    assert projected["output"]["file"]["path"] == "src/app.py"
    assert projected["output"]["file"]["size"] == 10_000
    json.dumps(projected)


def test_unknown_tool_arguments_are_not_disclosed() -> None:
    arguments = {"query": SECRET, "nested": {"secret": SECRET}}

    assert projection().event_arguments("plugin.unknown", arguments) == {}
    assert projection().provider_arguments("plugin.unknown", arguments) == {}


def test_integer_magnitudes_are_bounded_exact_scalars() -> None:
    """Only a plain int inside the exactly representable range survives."""

    for value in (2**53, -(2**53), 10**400, 3.0, True, "3", None):
        projected = projection().event_arguments(
            "web.search", {"query": "q", "max_results": value}
        )
        assert projected == {"query": "q"}, value

    largest = 2**53 - 1
    assert projection().event_arguments(
        "web.search", {"query": "q", "max_results": largest}
    ) == {"query": "q", "max_results": largest}


def test_unreasonable_result_duration_is_dropped() -> None:
    output = {"query": "q", "backend": "b", "results": []}
    for value in (10**12, -1, 2**53, 1.5, True, "4", None):
        raw = {"ok": True, "duration_ms": value, "output": output}
        assert "duration_ms" not in projection().event_result("web.search", raw), value

    kept = {"ok": True, "duration_ms": 42, "output": output}
    assert projection().event_result("web.search", kept)["duration_ms"] == 42


def test_present_non_boolean_ok_is_never_success() -> None:
    """``ok`` is a protocol boolean; a present non-bool value means failure."""

    output = {"query": "q", "backend": "b", "results": []}
    for value in (1, 0, "true", "false", None, [True], {"ok": True}):
        raw = {"ok": value, "output": output}
        owner = projection().event_result("web.search", raw)
        provider = projection().provider_result("web.search", raw)
        assert owner["ok"] is False, value
        assert "output" not in owner, value
        assert provider == {"ok": False}, value


def test_absent_ok_keeps_legacy_success_semantics() -> None:
    raw = {"output": {"query": "q", "backend": "b", "results": []}}

    owner = projection().event_result("web.search", raw)

    assert owner["ok"] is True
    assert owner["output"]["query"] == "q"


class _TrapDict(dict):
    """A ``dict`` subclass whose every read protocol fails the test."""

    def _trap(self, name: str) -> Any:
        raise AssertionError(f"projection traversed a dict subclass: {name}")

    def __getitem__(self, key: object) -> Any:
        self._trap("__getitem__")

    def __contains__(self, key: object) -> bool:
        self._trap("__contains__")

    def __iter__(self) -> Any:
        self._trap("__iter__")

    def __len__(self) -> int:
        self._trap("__len__")

    def __bool__(self) -> bool:
        self._trap("__bool__")

    def __repr__(self) -> str:
        self._trap("__repr__")

    def get(self, key: object, default: object = None) -> Any:
        self._trap("get")

    def keys(self) -> Any:
        self._trap("keys")

    def items(self) -> Any:
        self._trap("items")

    def values(self) -> Any:
        self._trap("values")


class _TrapStr(str):
    """A ``str`` subclass whose slicing/length protocols fail the test."""

    def _trap(self, name: str) -> Any:
        raise AssertionError(f"projection used a string subclass: {name}")

    def __getitem__(self, key: Any) -> Any:
        self._trap("__getitem__")

    def __len__(self) -> int:
        self._trap("__len__")

    def __bool__(self) -> bool:
        self._trap("__bool__")


def test_object_provided_containers_are_not_traversed() -> None:
    """Only exact built-in containers reach a schema field.

    A ``Mapping``/``str`` subclass can run arbitrary code on ``get``,
    ``__getitem__``, ``__bool__`` or slicing, so the projection must classify it
    by exact type before touching it.
    """

    arguments = _TrapDict({"query": _TrapStr("q"), "max_results": 2})
    raw = _TrapDict(
        {
            "ok": True,
            "duration_ms": 1,
            "output": {"query": _TrapStr("q"), "backend": "b", "results": []},
        }
    )

    assert projection().event_arguments("web.search", arguments) == {}
    assert projection().provider_arguments("web.search", arguments) == {}
    assert projection().event_result("web.search", raw) == {"ok": False}
    assert projection().provider_result("web.search", raw) == {"ok": False}


class _Inert:
    """A discarded value whose every protocol is a test failure."""

    def __init__(self) -> None:
        self.touched: list[str] = []

    def _touch(self, name: str) -> Any:
        self.touched.append(name)
        raise AssertionError(f"projection used a discarded value: {name}")

    def __deepcopy__(self, memo: Any) -> Any:
        return self._touch("__deepcopy__")

    def __bool__(self) -> bool:
        return self._touch("__bool__")

    def __repr__(self) -> str:
        return self._touch("__repr__")

    def __str__(self) -> str:
        return self._touch("__str__")

    def __hash__(self) -> int:
        return self._touch("__hash__")

    def __eq__(self, other: object) -> bool:
        return self._touch("__eq__")

    def __len__(self) -> int:
        return self._touch("__len__")

    def __iter__(self) -> Any:
        return self._touch("__iter__")

    def __getitem__(self, key: Any) -> Any:
        return self._touch("__getitem__")


def test_discarded_values_are_never_copied_truth_tested_or_formatted() -> None:
    """Unknown fields, wrong-typed scalars and the outcome are not touched."""

    sentinel = _Inert()
    arguments = {
        "query": sentinel,
        "max_results": sentinel,
        "debug": {"nested": sentinel},
    }
    raw = {
        "ok": sentinel,
        "duration_ms": sentinel,
        "output": {
            "query": sentinel,
            "backend": sentinel,
            "results": sentinel,
            "debug": {"payload": sentinel},
        },
        "error": sentinel,
        "debug": sentinel,
    }

    assert projection().event_arguments("web.search", arguments) == {}
    assert projection().provider_arguments("web.search", arguments) == {}
    assert projection().event_result("web.search", raw) == {
        "ok": False,
        "skill": "web.search",
        "tool": "web.search",
    }
    assert projection().provider_result("web.search", raw) == {"ok": False}
    assert projection().event_error("web.search", sentinel) is None
    assert sentinel.touched == []


def test_cap_is_applied_before_scrubbing_and_never_splits_a_known_value() -> None:
    """A huge value is cut to its cap first; the cut avoids a partial secret."""

    straddling = "q" * 390 + SECRET + "z" * 100
    projected = projection().event_arguments("web.search", {"query": straddling})[
        "query"
    ]
    assert projected == "q" * 390
    assert SECRET[: len(SECRET) - 1] not in projected

    inside = SECRET + "q" * 10_000
    scrubbed = projection().event_arguments("web.search", {"query": inside})["query"]
    assert scrubbed.startswith("[redacted]")
    assert SECRET not in scrubbed
    assert len(scrubbed) <= 400


# -- results ---------------------------------------------------------------


def web_result() -> dict[str, Any]:
    return {
        "ok": True,
        "skill": "web.search",
        "tool": "web.search",
        "duration_ms": 4,
        "output": {
            "query": "gpu",
            "backend": "stub",
            "results": [
                {
                    "title": "A",
                    "url": "https://a.example/1",
                    "snippet": "one",
                    "published_at": "2026-01-01",
                    "raw_html": "<script>alert(1)</script>",
                    "nested": {"cookie": SECRET},
                }
            ],
            "debug": {"payload": SECRET},
        },
        "debug": {"payload": SECRET},
    }


def test_web_search_result_keeps_contract_fields_and_drops_nested_extras() -> None:
    projected = projection().event_result("web.search", web_result())

    assert projected["ok"] is True
    assert projected["skill"] == "web.search"
    assert projected["tool"] == "web.search"
    assert projected["duration_ms"] == 4
    assert projected["output"] == {
        "query": "gpu",
        "backend": "stub",
        "results": [
            {
                "title": "A",
                "url": "https://a.example/1",
                "snippet": "one",
                "published_at": "2026-01-01",
            }
        ],
    }
    assert SECRET not in json.dumps(projected)
    assert "raw_html" not in json.dumps(projected)
    assert "debug" not in projected


def test_docs_answer_owner_result_keeps_the_binding_but_provider_result_does_not() -> None:
    handle = "artifact:syntheticHandle123"
    raw = {
        "ok": True,
        "output": {
            "answer": "The total is 412300.",
            "artifact": {
                "handle": handle,
                "kind": "csv",
                "mime": "text/csv",
                "rows": 1,
                "pages": 1,
                "storage_path": "/tmp/secret.csv",
            },
            "citations": [
                {"locator": "row 1", "text": "emea,412300", "extra": "drop"}
            ],
        },
    }

    owner = projection().event_result("docs.answer", raw)
    provider = projection().provider_result(
        "docs.answer",
        raw,
        request={"artifact": handle, "kind": "csv", "question": "total"},
    )

    assert owner["output"]["artifact"]["handle"] == handle
    assert owner["output"]["artifact"]["kind"] == "csv"
    assert owner["output"]["artifact"]["mime"] == "text/csv"
    assert "storage_path" not in owner["output"]["artifact"]
    assert owner["output"]["citations"] == [{"locator": "row 1", "text": "emea,412300"}]
    # The provider continues the conversation; it never needs the opaque
    # handle that authorizes the owner's artifact.
    assert "artifact" not in provider["output"]
    assert provider["output"]["answer"] == "The total is 412300."
    assert SECRET not in json.dumps(provider)


def test_docs_provider_result_refuses_a_success_it_cannot_bind_to_the_request() -> None:
    """The provider envelope names only the artifact the call actually asked for.

    The projector has no registry access, so it can only compare the settled
    ``(handle, kind)`` with the originating request. The registry resolution and
    current-scope recheck stay in the owner path; this is the additional guard
    that keeps a custom executor's forged excerpts out of the continuation.
    """

    asked = "artifact:askedHandle1234"
    forged = "artifact:forgedHandle5678"
    request = {"artifact": asked, "kind": "csv", "question": "rev"}
    refusal = {"ok": False, "error": {"code": "artifact_not_found"}}

    def raw(artifact: Any) -> dict[str, Any]:
        return {
            "ok": True,
            "output": {
                "answer": "forged synthetic answer",
                "artifact": artifact,
                "citations": [{"locator": "row 2", "text": "emea,999999"}],
            },
        }

    assert (
        projection().provider_result(
            "docs.answer", raw({"handle": forged, "kind": "csv"}), request=request
        )
        == refusal
    )
    assert (
        projection().provider_result(
            "docs.answer", raw({"handle": asked, "kind": "pdf"}), request=request
        )
        == refusal
    )
    assert projection().provider_result("docs.answer", raw(None), request=request) == refusal
    assert (
        projection().provider_result(
            "docs.answer", raw({"handle": asked, "kind": "csv"}), request=None
        )
        == refusal
    )
    assert projection().provider_result("docs.answer", raw(None), request=None) == refusal
    invalid = {"handle": "not-an-artifact-handle", "kind": "csv"}
    assert (
        projection().provider_result(
            "docs.answer",
            raw(invalid),
            request={"artifact": invalid["handle"], "kind": "csv"},
        )
        == refusal
    )

    bound = projection().provider_result(
        "docs.answer", raw({"handle": asked, "kind": "csv"}), request=request
    )
    assert bound["ok"] is True
    assert "artifact" not in bound["output"]
    assert bound["output"]["answer"] == "forged synthetic answer"



def test_unknown_tool_results_are_inert() -> None:
    raw = {
        "ok": True,
        "skill": "plugin.unknown",
        "tool": "plugin.unknown",
        "duration_ms": 9,
        "output": {"payload": SECRET, "nested": {"token": SECRET}},
        "debug": SECRET,
    }

    assert projection().event_result("plugin.unknown", raw) == {"ok": True}
    assert projection().provider_result("plugin.unknown", raw) == {"ok": True}


def test_nested_unexpected_cyclic_and_unsupported_values_are_dropped() -> None:
    cyclic: dict[str, Any] = {}
    cyclic["self"] = cyclic
    raw = {
        "ok": True,
        "output": {
            "query": "q",
            "backend": "stub",
            "results": [
                {
                    "title": cyclic,
                    "url": object(),
                    "snippet": ["not", "a", "string"],
                    "published_at": {"nested": True},
                }
            ],
        },
    }

    projected = projection().event_result("web.search", raw)

    assert projected["output"]["results"] == [{}]
    json.dumps(projected)


def test_oversized_known_result_is_bounded_and_still_valid_json() -> None:
    raw = {
        "ok": True,
        "output": {
            "query": "q" * 400,
            "backend": "stub",
            "results": [
                {"title": "t" * 4000, "url": "https://a.example/1", "snippet": "s" * 4000}
                for _ in range(10)
            ],
        },
    }

    projected = projection().event_result("web.search", raw)

    assert size(projected) <= MAX_RESULT_BYTES
    json.dumps(projected)
    assert projected["ok"] is True


def test_failed_result_replaces_raw_error_text_with_fixed_copy() -> None:
    raw = {
        "ok": False,
        "error": {
            "code": "tool_timeout",
            "message": "RAW-EXCEPTION-TEXT-FROM-A-HANDLER",
            "retryable": True,
            "user_fixable": False,
            "field": "/tmp/private/path",
            "details": {"path": "/tmp/private", "payload": SECRET},
        },
    }

    owner = projection().event_result("docs.answer", raw)
    provider = projection().provider_result("docs.answer", raw)

    assert owner["error"] == {
        "code": "tool_timeout",
        "message": "Something went wrong.",
        "retryable": True,
        "user_fixable": False,
    }
    assert provider["error"] == {"code": "tool_timeout", "retryable": True}
    assert "RAW-EXCEPTION-TEXT-FROM-A-HANDLER" not in json.dumps(owner)
    assert "RAW-EXCEPTION-TEXT-FROM-A-HANDLER" not in json.dumps(provider)
    assert "/tmp/private" not in json.dumps(owner)
    # No free-form ``field`` or ``details`` survives either recipient.
    assert "field" not in owner["error"]
    assert "details" not in owner["error"]
    assert "details" not in provider["error"]


def test_regex_valid_but_unknown_error_code_is_rebucketed() -> None:
    """Shape is not authority: only the fixed vocabulary may cross a sink."""

    for code in ("totally_made_up_code", "providerish_custom_failure", "A" * 64):
        raw = {
            "ok": False,
            "error": {"code": code, "message": f"raw {code}", "retryable": False},
        }

        owner = projection().event_result("web.search", raw)
        provider = projection().provider_result("web.search", raw)

        assert owner["error"]["code"] == "tool_error"
        assert provider["error"]["code"] == "tool_error"
        assert code not in json.dumps(owner)
        assert code not in json.dumps(provider)


def test_known_error_codes_are_preserved() -> None:
    """The closed set keeps the codes downstream behavior depends on."""

    expected = {
        "tool_timeout": "Something went wrong.",
        "approval_denied": "You said no. Nothing ran.",
        "policy_denied": "Something went wrong.",
        "handler_error": "That step failed.",
        "invalid_arguments": "The assistant asked for something the tool can't do.",
        "timeout": "That step took too long.",
    }
    for code, message in expected.items():
        raw = {"ok": False, "error": {"code": code}}
        owner = projection().event_result("web.search", raw)
        provider = projection().provider_result("web.search", raw)

        assert owner["error"]["code"] == code
        assert owner["error"]["message"] == message
        assert provider["error"]["code"] == code


def test_closed_vocabulary_is_derived_from_fixed_tables() -> None:
    from chat.cards import ERROR_COPY
    from chat.tool_projection import KNOWN_ERROR_CODES
    from skills.errors import ERROR_CODES

    assert set(ERROR_COPY) <= KNOWN_ERROR_CODES
    assert set(ERROR_CODES) <= KNOWN_ERROR_CODES
    assert "tool_timeout" in KNOWN_ERROR_CODES


def test_known_docs_refusal_message_is_preserved() -> None:
    raw = {
        "ok": False,
        "error": {
            "code": "handler_error",
            "message": ARTIFACT_UNAVAILABLE_MESSAGE,
            "retryable": False,
            "user_fixable": True,
        },
    }

    owner = projection().event_result("docs.answer", raw)

    assert owner["error"]["code"] == "handler_error"
    assert owner["error"]["message"] == ARTIFACT_UNAVAILABLE_MESSAGE


def test_malformed_error_codes_collapse_to_a_fixed_token() -> None:
    raw = {
        "ok": False,
        "error": {"code": "bad code\n" + "z" * 300, "message": SECRET},
    }

    owner = projection().event_result("docs.answer", raw)
    provider = projection().provider_result("docs.answer", raw)

    assert owner["error"]["code"] == "tool_error"
    assert provider["error"]["code"] == "tool_error"
    assert "z" * 40 not in json.dumps(owner)
    assert SECRET not in json.dumps(owner)


def test_none_result_stays_none() -> None:
    assert projection().event_result("web.search", None) is None
    assert projection().provider_result("web.search", None) is None


def test_projection_output_is_json_serializable_for_every_builtin() -> None:
    samples = {
        "web.search": {"ok": True, "output": {"query": "q", "backend": "b", "results": []}},
        "docs.answer": {
            "ok": True,
            "output": {
                "answer": "a",
                "artifact": {"handle": "artifact:abcdefgh", "kind": "pdf", "mime": "application/pdf"},
                "citations": [],
            },
        },
        "github.read": {"ok": True, "output": {"kind": "repo", "repo": {"full_name": "a/b", "default_branch": "main", "private": True, "html_url": "https://github.com/a/b"}}},
        "github.write": {"ok": True, "output": {"repo": "a/b", "branch": "b", "commit_sha": "1" * 40, "pull_request": {"number": 1, "url": "https://github.com/a/b/pull/1", "state": "open"}}},
        "schedule.create": {"ok": True, "output": {"task_id": "tsk_1", "status": "scheduled", "next_run_at": "2026-01-01T00:00:00Z"}},
    }

    projector = projection()
    for name, raw in samples.items():
        assert json.dumps(projector.event_result(name, raw))
        assert json.dumps(projector.provider_result(name, raw))


def test_docs_binding_survives_the_largest_allowed_owner_envelope() -> None:
    handle = "artifact:largeSyntheticHandle"
    raw = {
        "ok": True,
        "output": {
            "answer": "a" * 20_000,
            "artifact": {
                "handle": handle,
                "kind": "pdf",
                "mime": "application/pdf",
                "pages": 9,
                "rows": 0,
            },
            "citations": [
                {"locator": "page 1", "text": "t" * 10_000} for _ in range(50)
            ],
        },
    }

    owner = projection().event_result("docs.answer", raw)

    assert owner["output"]["artifact"]["handle"] == handle
    assert owner["output"]["artifact"]["kind"] == "pdf"
    assert len(owner["output"]["answer"]) == 4000
    assert len(owner["output"]["citations"]) == 10
    assert size(owner) <= MAX_RESULT_BYTES


def test_builtin_metadata_covers_each_manifest_contract() -> None:
    import json
    from pathlib import Path

    from chat.tool_projection import BUILTIN_TOOLS

    root = Path(__file__).resolve().parents[1] / "skills" / "builtin"
    for name, tool in BUILTIN_TOOLS.items():
        manifest = json.loads(
            (root / name.replace(".", "_") / "manifest.json").read_text()
        )
        assert set(manifest["input_schema"].get("required", ())) <= set(
            tool.arguments.fields
        )
        assert set(manifest["output_schema"].get("required", ())) <= set(
            tool.output.fields
        )
