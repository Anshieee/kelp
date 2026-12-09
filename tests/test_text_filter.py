"""Pure streaming filter for already-configured exact values.

These tests use only synthetic values. Nothing here reads the environment, a
secret store, a provider, the network, or a staging service. The filter's whole
contract is local: given a finite tuple of exact strings the caller already
trusts as configured values, emit only text that cannot become one of them when
the turn's output is concatenated, and latch once one is seen.

The oracle below is deliberately brute force. It recomputes, for every character
offset, the set of start positions whose current interval is a prefix of some
configured value. If a complete value ends there, the only safe output is the
prefix before the earliest such start, including an earlier, still-unresolved
longer candidate. That is the overlap rule the stream implementation must match.
"""

from __future__ import annotations

import itertools
import random
from collections.abc import Iterator

import pytest

from kernel.text_filter import (
    MAX_TOTAL_CHARS,
    MAX_VALUES,
    MAX_VALUE_CHARS,
    REDACTION_MARKER,
    ConfiguredTextFilter,
    UnsupportedTextFilterConfiguration,
)


def _oracle(values: tuple[str, ...], text: str) -> tuple[str, bool]:
    """Brute-force reference: ``(safe_output, matched)`` after a whole turn."""

    unique = tuple(dict.fromkeys(values))
    active: set[int] = set()
    for index in range(len(text)):
        active = {
            start
            for start in active
            if any(value.startswith(text[start : index + 1]) for value in unique)
        }
        if any(value.startswith(text[index]) for value in unique):
            active.add(index)
        if any(text[start : index + 1] in unique for start in active):
            return text[: min(active)], True
    if active:
        return text[: min(active)], False
    return text, False


def _marker_can_complete(values: tuple[str, ...]) -> bool:
    """Brute-force reference: can some ``emitted + marker`` hold a value?

    An occurrence that touches the marker either starts at an offset inside the
    marker, or starts in the emitted text and runs into the marker.
    """

    for value in values:
        for offset in range(len(REDACTION_MARKER)):
            if REDACTION_MARKER[offset:].startswith(value):
                return True
        for split in range(1, len(value)):
            if REDACTION_MARKER.startswith(value[split:]):
                return True
    return False


def _segmentations(text: str) -> Iterator[tuple[str, ...]]:
    """Every way to cut one turn into consecutive non-empty feed chunks."""

    if not text:
        yield ()
        return
    for mask in range(1 << (len(text) - 1)):
        parts: list[str] = []
        start = 0
        for index in range(len(text) - 1):
            if mask & (1 << index):
                parts.append(text[start : index + 1])
                start = index + 1
        parts.append(text[start:])
        yield tuple(parts)


def _stream(
    values: tuple[str, ...], segments: tuple[str, ...]
) -> tuple[str, bool, ConfiguredTextFilter]:
    stream = ConfiguredTextFilter(values)
    emitted = [stream.feed(segment) for segment in segments]
    return "".join(emitted), stream.matched, stream


class _NoAccessStr(str):
    """A string subclass whose instance methods must never be called."""

    def __len__(self) -> int:
        raise AssertionError("subclass __len__ accessed")

    def __iter__(self) -> Iterator[str]:
        raise AssertionError("subclass __iter__ accessed")

    def __add__(self, other: str) -> str:
        raise AssertionError("subclass __add__ accessed")

    def __getitem__(self, key: int | slice) -> str:
        raise AssertionError("subclass __getitem__ accessed")

    def __bool__(self) -> bool:
        raise AssertionError("subclass __bool__ accessed")


# -- progressive safe prefix -------------------------------------------------


def test_emits_only_prefix_before_a_candidate() -> None:
    stream = ConfiguredTextFilter(("TOKEN123",))

    assert stream.feed("hello TOK") == "hello "
    assert stream.pending_chars == 3
    assert stream.matched is False

    assert stream.feed("EN123 and more") == ""
    assert stream.pending_chars == 0
    assert stream.matched is True


def test_shorter_match_inside_earlier_candidate_releases_nothing() -> None:
    """The critical overlap: ``cde`` completes inside unresolved ``abcdef``."""

    stream = ConfiguredTextFilter(("abcdef", "cde"))

    assert stream.feed("xxab") == "xx"
    assert stream.pending_chars == 2

    # ``cde`` is complete, but the longer candidate started two characters
    # earlier. Releasing "ab" at the shorter match boundary would expose the
    # beginning of a configured value.
    assert stream.feed("cde") == ""
    assert stream.matched is True
    assert stream.pending_chars == 0


def test_short_value_that_is_prefix_of_long_value_matches_at_that_chunk() -> None:
    stream = ConfiguredTextFilter(("abc", "abcdef"))

    assert stream.feed("xxab") == "xx"
    assert stream.pending_chars == 2

    # ``abc`` is complete; the longer value could extend, but a complete exact
    # match latches immediately and the unresolved prefix stays suppressed.
    assert stream.feed("c") == ""
    assert stream.matched is True
    assert stream.pending_chars == 0


def test_false_prefix_is_released_when_it_cannot_extend() -> None:
    stream = ConfiguredTextFilter(("abc",))

    assert stream.feed("abx") == "abx"
    assert stream.pending_chars == 0
    assert stream.matched is False

    assert stream.feed("abc") == ""
    assert stream.matched is True


def test_match_latches_and_suppresses_the_rest_of_the_turn() -> None:
    stream = ConfiguredTextFilter(("SECRET",))

    assert stream.feed("a SECRET b ") == "a "
    assert stream.matched is True

    # No inline replacement marker, and no later safe text for this turn.
    assert stream.feed("SECRET again") == ""
    assert stream.feed("tail") == ""
    assert stream.close() is None
    assert stream.feed("SECRET") == ""


def test_unicode_values_are_exact_and_split_across_feeds() -> None:
    stream = ConfiguredTextFilter(("па🔒роль", "秘密の値"))

    assert stream.feed("до ") == "до "
    assert stream.feed("па🔒") == ""
    assert stream.feed("роль!") == ""
    assert stream.matched is True
    assert stream.pending_chars == 0


def test_matching_is_exact_without_unicode_normalization() -> None:
    stream = ConfiguredTextFilter(("Straße",))

    assert stream.feed("Strasse") == "Strasse"
    assert stream.matched is False

    assert stream.feed("Straße") == ""
    assert stream.matched is True


# -- terminal close ----------------------------------------------------------


def test_close_drops_unresolved_carry_and_is_idempotent() -> None:
    stream = ConfiguredTextFilter(("abcdef",))

    assert stream.feed("xxabc") == "xx"
    assert stream.pending_chars == 3

    assert stream.close() is None
    assert stream.pending_chars == 0
    assert stream.close() is None

    assert stream.feed("def") == ""
    assert stream.matched is False


def test_close_does_not_release_a_partial_seen_at_end_of_turn() -> None:
    stream = ConfiguredTextFilter(("TOPSECRET",))

    assert stream.feed("visible TOPSEC") == "visible "
    assert stream.pending_chars == 6

    stream.close()
    assert stream.pending_chars == 0
    assert stream.feed("RET") == ""


# -- normal finish marker ----------------------------------------------------

# Local's per-launch owner/CSRF/session values are random lowercase hex. Fixed
# stand-ins make each prefix case deterministic: the reply is the installed
# wheel fixture's text, and the owner value starts with its last one, two, or
# four characters.
_FIXTURE_REPLY = "synthetic-rust-local-text-9f3a"
_REPLY_SPLITS = {
    "whole": (_FIXTURE_REPLY,),
    "fixture-chunks": ("synthetic-rust-local-", "text-9f3a"),
    "per-character": tuple(_FIXTURE_REPLY),
}


def _local_values(owner_head: str) -> tuple[str, str, str]:
    """Owner, CSRF, and session values shaped like Local's (64, 32, 64 hex)."""

    return (owner_head + "0" * 64)[:64], "5" * 32, "7" * 64


@pytest.mark.parametrize("split", sorted(_REPLY_SPLITS))
@pytest.mark.parametrize(
    ("owner_head", "expected"),
    [
        ("a", "synthetic-rust-local-text-9f3"),
        ("3a", "synthetic-rust-local-text-9f"),
        ("9f3a", "synthetic-rust-local-text-"),
    ],
)
def test_finish_marks_a_withheld_value_prefix_without_releasing_it(
    owner_head: str, expected: str, split: str
) -> None:
    values = _local_values(owner_head)
    stream = ConfiguredTextFilter(values)

    emitted = "".join(stream.feed(chunk) for chunk in _REPLY_SPLITS[split])

    assert emitted == expected
    assert stream.pending_chars == len(owner_head)
    assert stream.finish() == REDACTION_MARKER
    assert stream.pending_chars == 0
    for value in values:
        assert value not in emitted + REDACTION_MARKER
    # Terminal and idempotent, like close().
    assert stream.finish() == ""
    assert stream.feed(owner_head) == ""


@pytest.mark.parametrize("split", sorted(_REPLY_SPLITS))
def test_finish_adds_nothing_when_no_prefix_is_withheld(split: str) -> None:
    stream = ConfiguredTextFilter(_local_values("b"))

    emitted = "".join(stream.feed(chunk) for chunk in _REPLY_SPLITS[split])

    assert emitted == _FIXTURE_REPLY
    assert stream.pending_chars == 0
    assert stream.finish() == ""


def test_finish_adds_nothing_to_an_ordinary_reply() -> None:
    stream = ConfiguredTextFilter(_local_values("a"))
    reply = "Done: the build is at 9f3a."

    assert stream.feed(reply) == reply
    assert stream.finish() == ""


def test_finish_after_a_match_or_close_adds_nothing() -> None:
    matched = ConfiguredTextFilter(("TOPSECRET",))
    assert matched.feed("x TOPSECRET y") == "x "
    assert matched.matched is True
    assert matched.finish() == ""

    closed = ConfiguredTextFilter(("TOPSECRET",))
    assert closed.feed("visible TOPSEC") == "visible "
    closed.close()
    assert closed.finish() == ""


def test_finish_with_an_empty_value_set_adds_nothing() -> None:
    stream = ConfiguredTextFilter(())

    assert stream.feed("anything [") == "anything ["
    assert stream.finish() == ""


@pytest.mark.parametrize(
    "value",
    ["acte", "[red", "key[", "x[reda", REDACTION_MARKER],
    ids=["inside", "prefix", "ends-with-bracket", "ends-with-prefix", "whole"],
)
def test_finish_drops_without_a_marker_that_could_complete_a_value(
    value: str,
) -> None:
    assert _marker_can_complete((value,))
    stream = ConfiguredTextFilter(("TOPSECRET", value))

    assert stream.feed("visible TOPSEC") == "visible "
    assert stream.finish() == ""
    assert stream.pending_chars == 0


def test_feed_after_match_is_inert_even_for_non_string_input() -> None:
    stream = ConfiguredTextFilter(("VALUE",))
    assert stream.feed("VALUE") == ""
    assert stream.matched is True

    assert stream.feed(123) == ""  # type: ignore[arg-type]


def test_feed_after_close_is_inert_even_for_non_string_input() -> None:
    stream = ConfiguredTextFilter(("VALUE",))
    stream.close()

    assert stream.feed(123) == ""  # type: ignore[arg-type]


def test_feed_rejects_non_string_before_a_terminal_state() -> None:
    stream = ConfiguredTextFilter(("VALUE",))

    with pytest.raises(TypeError, match="^text must be a string$"):
        stream.feed(123)  # type: ignore[arg-type]


# -- read-only diagnostics ---------------------------------------------------


def test_diagnostics_are_read_only_properties() -> None:
    stream = ConfiguredTextFilter(("VALUE",))

    with pytest.raises(AttributeError):
        stream.matched = True  # type: ignore[misc]
    with pytest.raises(AttributeError):
        stream.pending_chars = 0  # type: ignore[misc]


# -- configuration caps ------------------------------------------------------


def _config_message(values: object) -> str:
    with pytest.raises(UnsupportedTextFilterConfiguration) as caught:
        ConfiguredTextFilter(values)  # type: ignore[arg-type]
    return str(caught.value)


def test_unsupported_configurations_share_one_content_free_message() -> None:
    marker = "synthetic-marker-value"
    aggregate_size = MAX_VALUE_CHARS
    aggregate_count = MAX_TOTAL_CHARS // aggregate_size + 1
    aggregate = [
        f"{index:02d}" + "x" * (aggregate_size - 2) for index in range(aggregate_count)
    ]

    messages = [
        _config_message([marker, ""]),
        _config_message([marker, 123]),
        _config_message([marker, b"bytes"]),
        _config_message([marker, "x" * (MAX_VALUE_CHARS + 1)]),
        _config_message([f"v{index}" for index in range(MAX_VALUES + 1)]),
        _config_message(aggregate),
        _config_message(marker),
        _config_message(None),
    ]

    assert len(set(messages)) == 1
    assert marker not in messages[0]
    assert "synthetic" not in messages[0]


def test_over_limit_value_is_rejected_not_silently_skipped() -> None:
    """A file with one supported and one unsupported value must not pass."""

    with pytest.raises(UnsupportedTextFilterConfiguration):
        ConfiguredTextFilter(("supported-value", "x" * (MAX_VALUE_CHARS + 1)))


def test_exact_count_and_aggregate_limits_are_accepted() -> None:
    by_count = tuple(f"v{index}" for index in range(MAX_VALUES))
    ConfiguredTextFilter(by_count)

    aggregate_count = MAX_TOTAL_CHARS // MAX_VALUE_CHARS
    by_aggregate = tuple(
        f"{index:02d}" + "x" * (MAX_VALUE_CHARS - 2) for index in range(aggregate_count)
    )
    assert sum(map(len, by_aggregate)) == MAX_TOTAL_CHARS
    ConfiguredTextFilter(by_aggregate)


def test_empty_trusted_value_set_is_vacuously_safe() -> None:
    stream = ConfiguredTextFilter(())

    assert stream.feed("ordinary ") == "ordinary "
    assert stream.feed("text") == "text"
    assert stream.matched is False
    assert stream.pending_chars == 0
    stream.close()


def test_empty_config_keeps_type_and_terminal_behavior() -> None:
    stream = ConfiguredTextFilter(())

    with pytest.raises(TypeError, match="^text must be a string$"):
        stream.feed(_NoAccessStr("ordinary"))  # type: ignore[arg-type]
    assert stream.feed("still works") == "still works"

    stream.close()
    assert stream.feed(_NoAccessStr("ordinary")) == ""  # type: ignore[arg-type]


def test_exact_str_boundaries_reject_subclasses_without_access() -> None:
    synthetic = "synthetic-subclass-value"

    with pytest.raises(UnsupportedTextFilterConfiguration) as caught:
        ConfiguredTextFilter([_NoAccessStr(synthetic)])
    assert str(caught.value) == "unsupported text filter configuration"
    assert synthetic not in str(caught.value)

    with pytest.raises(UnsupportedTextFilterConfiguration):
        ConfiguredTextFilter(_NoAccessStr(synthetic))  # type: ignore[arg-type]

    stream = ConfiguredTextFilter(("VALUE",))
    with pytest.raises(TypeError, match="^text must be a string$"):
        stream.feed(_NoAccessStr("VALUE"))  # type: ignore[arg-type]

    stream.close()
    assert stream.feed(_NoAccessStr("VALUE")) == ""  # type: ignore[arg-type]


def test_duplicate_values_do_not_change_behavior() -> None:
    stream = ConfiguredTextFilter(("REPEAT", "REPEAT", "OTHER"))

    assert stream.feed("x REPEAT") == "x "
    assert stream.matched is True


# -- oracle comparisons ------------------------------------------------------


@pytest.mark.parametrize(
    "values",
    [
        ("a",),
        ("ab", "ba"),
        ("ab", "b"),
        ("aa", "aab", "ab", "baa", "aba"),
        ("abab", "baba", "aba", "bab"),
        ("aabaa", "ab", "baa", "aaba"),
    ],
)
def test_exhaustive_small_alphabet_matches_oracle_for_every_segmentation(
    values: tuple[str, ...],
) -> None:
    max_length = max(map(len, values))

    for length in range(7):
        for characters in itertools.product("ab", repeat=length):
            text = "".join(characters)
            expected, expected_matched = _oracle(values, text)
            for segments in _segmentations(text):
                emitted, matched, stream = _stream(values, segments)

                assert emitted == expected
                assert matched is expected_matched
                for value in values:
                    assert value not in emitted
                assert stream.pending_chars <= max_length - 1
                if expected_matched:
                    assert stream.pending_chars == 0
                else:
                    assert stream.pending_chars == len(text) - len(emitted)

                tail = stream.finish()
                withheld = not expected_matched and len(emitted) < len(text)
                marked = withheld and not _marker_can_complete(values)
                assert tail == (REDACTION_MARKER if marked else "")
                for value in values:
                    assert value not in emitted + tail
                assert stream.pending_chars == 0
                assert stream.feed("ab") == ""


def test_random_alphabet_matches_oracle_and_never_emits_a_value() -> None:
    rng = random.Random(20261129)
    alphabet = "abc"

    for _ in range(300):
        values = tuple(
            {
                "".join(rng.choice(alphabet) for _ in range(rng.randint(1, 5)))
                for _ in range(rng.randint(1, 4))
            }
        )
        text = "".join(rng.choice(alphabet) for _ in range(rng.randint(0, 18)))
        expected, expected_matched = _oracle(values, text)

        segments: list[str] = []
        offset = 0
        while offset < len(text):
            step = rng.randint(1, min(4, len(text) - offset))
            segments.append(text[offset : offset + step])
            offset += step

        stream = ConfiguredTextFilter(values)
        emitted: list[str] = []
        for segment in segments:
            emitted.append(stream.feed(segment))
            combined = "".join(emitted)
            for value in values:
                assert value not in combined
            assert stream.pending_chars <= max(map(len, values)) - 1

        combined = "".join(emitted)
        assert combined == expected
        assert stream.matched is expected_matched
        if expected_matched:
            assert stream.pending_chars == 0
        else:
            assert stream.pending_chars == len(text) - len(combined)

        tail = stream.finish()
        withheld = not expected_matched and len(combined) < len(text)
        marked = withheld and not _marker_can_complete(values)
        assert tail == (REDACTION_MARKER if marked else "")
        for value in values:
            assert value not in combined + tail
        assert stream.pending_chars == 0
        assert stream.feed(text) == ""


def test_random_marker_alphabet_never_lets_finish_complete_a_value() -> None:
    # Values and text drawn from the marker's own characters, so the marker
    # safety check is exercised on both sides of its boundary.
    rng = random.Random(20261210)
    alphabet = "[reda"
    marked_turns = 0
    unmarked_withheld_turns = 0

    for _ in range(3000):
        values = tuple(
            {
                "".join(rng.choice(alphabet) for _ in range(rng.randint(1, 6)))
                for _ in range(rng.randint(1, 3))
            }
        )
        text = "".join(rng.choice(alphabet) for _ in range(rng.randint(0, 16)))
        expected, expected_matched = _oracle(values, text)

        stream = ConfiguredTextFilter(values)
        emitted: list[str] = []
        offset = 0
        while offset < len(text):
            step = rng.randint(1, min(4, len(text) - offset))
            emitted.append(stream.feed(text[offset : offset + step]))
            offset += step
        combined = "".join(emitted)
        tail = stream.finish()

        assert combined == expected
        withheld = not expected_matched and len(combined) < len(text)
        marked = withheld and not _marker_can_complete(values)
        assert tail == (REDACTION_MARKER if marked else "")
        for value in values:
            assert value not in combined + tail
        marked_turns += marked
        unmarked_withheld_turns += withheld and not marked

    # Both branches of the safety check were exercised.
    assert marked_turns > 0
    assert unmarked_withheld_turns > 0
