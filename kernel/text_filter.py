"""Bounded streaming filter for configured exact values.

The filter protects values the caller already trusts as configuration: a finite
set of exact, non-empty plain strings (for example the values ``ChatService``
already captures under its existing minimum-length policy). It performs no
secret discovery, reads no environment, and never returns, formats, or logs a
value. There is no value-to-marker identity: a match only latches a boolean.

Configured values and feed text are classified with ``type(...) is str`` before
any length, iteration, addition, indexing, or truth check. A ``str`` subclass is
therefore rejected at the boundary with a fixed, content-free error instead of
being allowed to run subclass code inside the filter.

Contract
--------

``feed(text)`` returns the safe prefix of one turn's text. A character may be
returned only when no configured value can still be completed using it or any
later character of the turn. Concretely, output stops at the earliest start of
a still-active prefix; if a complete value ends first, ``matched`` latches and
the remainder of the turn is suppressed. Nothing is replaced inline, because a
replacement string could itself be a configured value. ``close()`` is terminal
for normal, error, and cancellation paths: it drops the unresolved carry,
is idempotent, and makes later feeds inert.

``finish()`` is the normal-end-of-turn variant of ``close()``. It is equally
terminal and never releases the carry, but when a nonempty carry is withheld
it returns the fixed ``REDACTION_MARKER`` so the caller can append it instead
of silently ending the text early. The marker is fixed and carries no length,
offset, or content of the withheld text. It is returned only when the
configured set makes it provably safe to append after any emitted text: no
value is a substring of the marker, and no value ends with a non-empty prefix
of the marker. Any occurrence of a value in ``emitted + marker`` that touches
the marker would need one of those two shapes, and the emitted text itself
never holds a complete value. If the configured set fails that check,
``finish()`` returns ``""`` and the carry is dropped exactly as ``close()``
does.

The overlap rule matters. If a shorter value completes *inside* a longer value
that started earlier and is still unresolved, the boundary is the longer
candidate's start, not the shorter match's start. For example, with values
``{"abcdef", "cde"}``, feeding ``"ab"`` then ``"cde"`` releases nothing: ``cde``
is complete, but ``ab`` is the beginning of the earlier ``abcdef`` candidate.

Algorithm
---------

A compact deterministic Aho-Corasick automaton over the unique configured
values finds every prefix of every value in one pass. Its state is the longest
suffix of the consumed text that is a trie prefix, and the failure chain holds
all shorter active prefixes. Therefore the earliest active candidate starts at
``consumed - depth(state)``. At a complete match, the same state depth is at
least the match length (a complete match is a suffix), so the emitted prefix can
never include text from an earlier overlapping candidate. The carry after each
feed is exactly that unresolved suffix, bounded by the longest proper prefix of
any configured value.

Scanning is linear: each ``feed`` is amortized ``O(len(text) + len(carry))``
because a failure step and a trie step cancel against a depth increase, and no
whole-turn history is retained. Retained state is bounded by
``O(total configured characters)`` for the automaton plus the carry, which is at
most the longest proper prefix of any configured value. Each feed additionally
allocates one transient ``buffer`` of ``len(carry) + len(text)`` and returns one
prefix slice of it, so transient per-chunk memory is ``O(len(text) + len(carry))``;
neither the buffer nor the returned slice is retained across feeds. The trie
holds at most one node per configured character and failure links are computed
breadth-first; configuration is capped individually and in aggregate so
construction, retained memory, and the carry all stay bounded. Any unsupported
configuration raises one fixed, content-free exception rather than silently
filtering only part of the trusted set. No second cap on caller/provider chunk
size is applied here.

An empty trusted set takes a fast path that returns each exact-``str`` chunk
unchanged and retains no carry: there is no configured value for the filter to
guard. The caller's collection policy still decides whether it has any values to
protect.
"""

from __future__ import annotations

from collections import deque
from collections.abc import Iterable
from typing import Final

__all__ = [
    "ConfiguredTextFilter",
    "MAX_TOTAL_CHARS",
    "MAX_VALUES",
    "MAX_VALUE_CHARS",
    "REDACTION_MARKER",
    "UnsupportedTextFilterConfiguration",
]

#: Bounds sized for the expected configured values: provider tokens and other
#: short secrets. 64 values, 4096 characters each, and 16384 characters in all
#: keep the trie compact while leaving room for longer synthetic or tenant
#: values. A value outside these bounds is refused, never truncated or dropped.
MAX_VALUES: Final = 64
MAX_VALUE_CHARS: Final = 4096
MAX_TOTAL_CHARS: Final = 16384

#: Appended by the caller after ``finish()`` reports withheld text at a normal
#: end of turn. It matches the ``[redacted]`` wording used by the chat
#: scrubbers so a reader sees one redaction convention.
REDACTION_MARKER: Final = "[redacted]"

_CONFIG_ERROR = "unsupported text filter configuration"


class UnsupportedTextFilterConfiguration(ValueError):
    """The configured value set cannot be guarded with bounded resources.

    The message is fixed and content-free on purpose: configuration errors are
    the one place a careless ``repr`` could leak a value, so every rejection
    path uses the same type and the same text.
    """


class ConfiguredTextFilter:
    """Emit only text that cannot complete a configured exact value.

    ``values`` are trusted configuration, not untrusted input. Each must be an
    exact non-empty plain ``str`` (``type(value) is str``); subclasses,
    non-strings, empty strings, a bare string used as the whole collection, and
    over-limit sets are rejected with the fixed configuration exception before
    any method on a rejected value is called.
    """

    def __init__(self, values: Iterable[str]) -> None:
        if issubclass(type(values), (str, bytes, bytearray)):
            # Collection-level class check before iteration: a bare string
            # would otherwise be expanded into one pattern per character. This
            # also catches subclasses without calling their iteration methods.
            raise UnsupportedTextFilterConfiguration(_CONFIG_ERROR)
        try:
            iterator = iter(values)
        except TypeError:
            raise UnsupportedTextFilterConfiguration(_CONFIG_ERROR) from None

        unique: list[str] = []
        seen: set[str] = set()
        total = 0
        provided = 0
        for value in iterator:
            provided += 1
            if provided > MAX_VALUES:
                raise UnsupportedTextFilterConfiguration(_CONFIG_ERROR)
            if type(value) is not str or not value:
                raise UnsupportedTextFilterConfiguration(_CONFIG_ERROR)
            if len(value) > MAX_VALUE_CHARS:
                raise UnsupportedTextFilterConfiguration(_CONFIG_ERROR)
            if value in seen:
                continue
            seen.add(value)
            total += len(value)
            if total > MAX_TOTAL_CHARS:
                raise UnsupportedTextFilterConfiguration(_CONFIG_ERROR)
            unique.append(value)
        empty = not unique

        # The marker is only ever appended after emitted text, and emitted
        # text never holds a complete value. A value occurrence that touches
        # the marker therefore either starts inside it (the value is a
        # substring of the marker) or starts in emitted text and ends inside
        # it (the value ends with a non-empty prefix of the marker). Ruling out
        # both shapes once here makes the marker safe after any emitted text.
        marker_prefixes = tuple(
            REDACTION_MARKER[:end] for end in range(1, len(REDACTION_MARKER) + 1)
        )
        marker_safe = not any(
            value in REDACTION_MARKER or value.endswith(marker_prefixes)
            for value in unique
        )

        transitions: list[dict[str, int]] = [{}]
        failure: list[int] = [0]
        depth: list[int] = [0]
        terminal: list[bool] = [False]
        for value in unique:
            node = 0
            for character in value:
                child = transitions[node].get(character)
                if child is None:
                    child = len(transitions)
                    transitions[node][character] = child
                    transitions.append({})
                    failure.append(0)
                    depth.append(depth[node] + 1)
                    terminal.append(False)
                node = child
            terminal[node] = True

        # Breadth-first failure links. ``match[node]`` is true when this node or
        # any suffix on its failure chain is a complete configured value.
        matches = [False] * len(transitions)
        queue: deque[int] = deque()
        for child in transitions[0].values():
            matches[child] = terminal[child]
            queue.append(child)
        while queue:
            node = queue.popleft()
            for character, child in transitions[node].items():
                fallback = failure[node]
                while fallback and character not in transitions[fallback]:
                    fallback = failure[fallback]
                failure[child] = transitions[fallback].get(character, 0)
                matches[child] = terminal[child] or matches[failure[child]]
                queue.append(child)

        self._transitions = tuple(transitions)
        self._failure = tuple(failure)
        self._depth = tuple(depth)
        self._matches = tuple(matches)
        self._empty = empty
        self._marker_safe = marker_safe
        self._state = 0
        self._carry = ""
        self._matched = False
        self._closed = False

    @property
    def matched(self) -> bool:
        """Whether a complete configured value has been seen this turn."""

        return self._matched

    @property
    def pending_chars(self) -> int:
        """How many unresolved characters are held back (test/introspection)."""

        return len(self._carry)

    def feed(self, text: str) -> str:
        """Return the safe prefix of ``text`` and retain any unresolved suffix.

        After a match or ``close()`` this is inert and returns ``""``. In the
        non-terminal path, text must be an exact plain ``str`` before any
        length, addition, or indexing.
        """

        if self._closed or self._matched:
            return ""
        if type(text) is not str:
            raise TypeError("text must be a string")
        if self._empty:
            return text
        if not text:
            return ""

        buffer = self._carry + text
        latest_safe = 0
        state = self._state

        # The carry was already consumed into ``state``; continue at its end.
        for index in range(len(self._carry), len(buffer)):
            state = self._advance(state, buffer[index])
            boundary = index + 1 - self._depth[state]
            if boundary > latest_safe:
                latest_safe = boundary
            if self._matches[state]:
                self._matched = True
                self._state = 0
                self._carry = ""
                return buffer[:latest_safe]

        self._state = state
        self._carry = buffer[latest_safe:]
        return buffer[:latest_safe]

    def close(self) -> None:
        """Terminate the filter, dropping any unresolved carry."""

        self._closed = True
        self._state = 0
        self._carry = ""

    def finish(self) -> str:
        """Terminate at a normal end of turn, marking withheld text.

        Returns ``REDACTION_MARKER`` when a nonempty carry is withheld and the
        configured set cannot be completed by the marker, otherwise ``""``.
        The carry itself is never returned. Like ``close()`` this is terminal
        and idempotent: after a match, ``close()``, or an earlier ``finish()``
        there is no carry, so it returns ``""``.
        """

        withheld = bool(self._carry)
        self.close()
        return REDACTION_MARKER if withheld and self._marker_safe else ""

    def _advance(self, state: int, character: str) -> int:
        transitions = self._transitions
        while state and character not in transitions[state]:
            state = self._failure[state]
        return transitions[state].get(character, 0)
