"""One destination policy for the model-provider endpoint.

Readiness and completion used to build credential-bearing URLs independently:
``f"{base_url.rstrip('/')}/models"`` in :mod:`chat.api` and
``f"{base_url}/chat/completions"`` in
:mod:`kernel.providers.openai_compatible`. Two string builders meant two
guesses about what a configured value denotes, and neither rejected a URL that
carried credentials, a query, or a path that a downstream would normalise
differently. This module is the one parse both sides call, so a given
``KELP_PROVIDER_BASE_URL`` is either usable for both or rejected for both.

Accepted shapes:

* ``https://<host>[:port][/<path prefix>]`` — an exact HTTPS origin plus an
  optional deliberate path prefix. Any valid DNS name or unscoped IP literal
  is allowed, so a generic self-hosted gateway stays configuration rather
  than a code change. Dotted-numeric shorthand and IPv6 zone identifiers are
  refused because they do not name one exact destination.
* ``http://127.0.0.1:<port>[/<path prefix>]`` — the sealed Local fixture's
  development endpoint, and only that: the literal IPv4 address
  ``127.0.0.1`` with an explicit port. Cleartext to any other loopback
  address, to ``localhost``, or without a port is refused.

Rejected everywhere: a missing or non-text value, whitespace, control
characters, backslashes, non-ASCII, userinfo, a query, a fragment, a scheme
other than ``https``/``http``, an unusable host or port, and a path that is not
plain segments (percent-encoding, empty segments, ``.``/``..``). Each rejection
is a :class:`ProviderEndpointError` carrying a fixed code and message. The raw
configured value is never part of ``str()`` or ``repr()``: it may itself carry
a credential, and an error line must not become the place it leaks.

The returned :class:`ProviderEndpoint` is the only object callers should use to
build a URL. Its ``origin`` and ``path`` are validated data, not the original
string, so ``completions_url`` and ``models_url`` are exact by construction and
cannot be redirected to another host by path trickery.
"""

from __future__ import annotations

import ipaddress
import re
from dataclasses import dataclass
from urllib.parse import SplitResult, urlsplit

__all__ = [
    "COMPLETIONS_PATH",
    "MODELS_PATH",
    "ProviderEndpoint",
    "ProviderEndpointError",
    "parse_provider_endpoint",
]

#: The two credential-bearing paths this build derives from one endpoint.
COMPLETIONS_PATH = "/chat/completions"
MODELS_PATH = "/models"

#: Fixed error text. Never interpolated with the configured value, so an
#: operator-supplied string cannot ride into a log line or an error event.
_ERROR_MESSAGES: dict[str, str] = {
    "endpoint_missing": "The model provider base URL is empty.",
    "endpoint_not_text": "The model provider base URL must be a string.",
    "endpoint_whitespace": "The model provider base URL must not contain whitespace.",
    "endpoint_control": "The model provider base URL must not contain control characters.",
    "endpoint_backslash": "The model provider base URL must not contain a backslash.",
    "endpoint_non_ascii": "The model provider base URL must be ASCII.",
    "endpoint_fragment": "The model provider base URL must not contain a fragment.",
    "endpoint_query": "The model provider base URL must not contain a query string.",
    "endpoint_userinfo": "The model provider base URL must not contain credentials.",
    "endpoint_scheme": (
        "The model provider base URL must use https; http is allowed only for "
        "the literal IPv4 development endpoint 127.0.0.1."
    ),
    "endpoint_host": "The model provider base URL must name a valid host.",
    "endpoint_port": (
        "The model provider base URL must use a numeric port between 1 and 65535."
    ),
    "endpoint_cleartext": (
        "Cleartext http is allowed only for the literal IPv4 loopback address "
        "127.0.0.1 with an explicit port."
    ),
    "endpoint_path": (
        "The model provider base URL path must contain only plain segments "
        "(letters, digits, '.', '_', '~', '-'): no empty segment, no '..', and "
        "no percent-encoding."
    ),
}

#: One DNS label: letters, digits, inner hyphens, at most 63 characters.
_LABEL = r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?"
_HOSTNAME = re.compile(rf"^{_LABEL}(?:\.{_LABEL})*$")
_MAX_HOST = 253

#: A path prefix is a sequence of plain segments. No ``%``, ``:``, ``@``, ``;``,
#: or ``=``: those are where an upstream decoder could disagree with this
#: parser about where the destination ends.
_SEGMENT = re.compile(r"^[A-Za-z0-9._~-]+$")
#: A suffix this module derives itself; it must match the same alphabet.
_PATH = re.compile(r"^(?:/[A-Za-z0-9._~-]+)+$")

#: Dotted-numeric hosts that are not canonical IPv4 are the shorthand forms
#: resolvers reinterpret (``127.1``, ``1.2.3``, ``0x7f.0.0.1``). They are not
#: DNS names we can reason about, so they are refused instead of passed along.
#: Decimal labels cover abbreviated and integer forms; the ``0x`` alternative
#: covers the hexadecimal spelling some resolvers accept in the same position.
_NUMERIC_LABEL = r"(?:0[xX][0-9A-Fa-f]+|[0-9]+)"
_NUMERIC_HOST = re.compile(rf"^{_NUMERIC_LABEL}(?:\.{_NUMERIC_LABEL})*$")


class ProviderEndpointError(ValueError):
    """A fixed, non-echoing rejection of one configured base URL."""

    def __init__(self, code: str) -> None:
        self.code = code
        self.message = _ERROR_MESSAGES[code]
        super().__init__(self.message)

    def __str__(self) -> str:
        return self.message

    def __repr__(self) -> str:
        return f"ProviderEndpointError(code={self.code!r})"


def _reject(code: str) -> ProviderEndpointError:
    return ProviderEndpointError(code)


def _ip_literal(host: str):
    """The parsed IP address for a literal host, else ``None``."""

    try:
        return ipaddress.ip_address(host)
    except ValueError:
        return None


def _has_empty_port(parts: SplitResult) -> bool:
    """Whether the authority ends with a colon carrying no digits.

    ``urlsplit`` reports ``.port`` as ``None`` for both "no port" and
    "colon, then nothing", so the authority has to be inspected directly.
    An empty port is refused rather than read as the scheme default: the two
    spellings can make a different connection than the operator wrote.
    """

    netloc = parts.netloc
    if "@" in netloc:
        netloc = netloc.rsplit("@", 1)[1]
    if netloc.startswith("["):
        closing = netloc.find("]")
        if closing == -1:
            return False
        return netloc[closing + 1 :] == ":"
    return netloc.endswith(":")


def _path_prefix(raw_path: str) -> str:
    """Normalise the configured path to ``""`` or ``"/seg/seg"``.

    A single trailing slash is accepted and dropped, because configuration
    routinely ends a base URL that way. Everything else that a downstream could
    normalise differently is refused rather than repaired.
    """

    if raw_path in ("", "/"):
        return ""
    if not raw_path.startswith("/"):
        raise _reject("endpoint_path")
    if raw_path.endswith("/"):
        raw_path = raw_path[:-1]
    if not raw_path:
        return ""
    for segment in raw_path.split("/")[1:]:
        if not segment or segment in (".", "..") or not _SEGMENT.match(segment):
            raise _reject("endpoint_path")
    return raw_path


@dataclass(frozen=True)
class ProviderEndpoint:
    """A validated destination: exact origin plus a deliberate path prefix."""

    scheme: str
    host: str
    port: int | None
    path: str
    cleartext: bool = False

    @property
    def origin(self) -> str:
        """``scheme://host[:port]``, rebuilt from validated parts."""

        host = f"[{self.host}]" if ":" in self.host else self.host
        suffix = f":{self.port}" if self.port is not None else ""
        return f"{self.scheme}://{host}{suffix}"

    @property
    def display(self) -> str:
        """A safe-to-log rendering: origin plus the configured path."""

        return f"{self.origin}{self.path}"

    def url(self, suffix: str) -> str:
        """Resolve one of this module's fixed suffixes on the configured origin."""

        if _PATH.match(suffix) is None:
            raise ValueError("endpoint suffix must be plain path segments")
        return f"{self.origin}{self.path}{suffix}"

    @property
    def completions_url(self) -> str:
        return self.url(COMPLETIONS_PATH)

    @property
    def models_url(self) -> str:
        return self.url(MODELS_PATH)


def parse_provider_endpoint(raw: object) -> ProviderEndpoint:
    """Validate ``raw`` and return the destination both callers must use.

    Raises :class:`ProviderEndpointError` with a fixed message. The message and
    ``repr`` never include ``raw``.
    """

    if raw is None:
        raise _reject("endpoint_missing")
    if not isinstance(raw, str):
        raise _reject("endpoint_not_text")
    if not raw:
        raise _reject("endpoint_missing")
    if not raw.isascii():
        raise _reject("endpoint_non_ascii")
    if any(character.isspace() for character in raw):
        raise _reject("endpoint_whitespace")
    if any(ord(character) < 0x20 or ord(character) == 0x7F for character in raw):
        raise _reject("endpoint_control")
    if "\\" in raw:
        raise _reject("endpoint_backslash")
    if "#" in raw:
        raise _reject("endpoint_fragment")
    if "?" in raw:
        raise _reject("endpoint_query")

    try:
        parts = urlsplit(raw)
    except ValueError:
        raise _reject("endpoint_host") from None

    scheme = parts.scheme.lower()
    if scheme not in ("https", "http"):
        raise _reject("endpoint_scheme")
    if (
        parts.username is not None
        or parts.password is not None
        or "@" in parts.netloc
    ):
        raise _reject("endpoint_userinfo")
    if _has_empty_port(parts):
        raise _reject("endpoint_port")
    try:
        port = parts.port
    except ValueError:
        # A non-numeric or out-of-range port: ``urlsplit`` refuses to cast it.
        raise _reject("endpoint_port") from None
    if port is not None and not 1 <= port <= 65535:
        raise _reject("endpoint_port")

    try:
        host = parts.hostname
    except ValueError:
        raise _reject("endpoint_host") from None
    if not host:
        raise _reject("endpoint_host")
    if "%" in host:
        # A scoped IPv6 literal (``fe80::1%eth0`` / ``%25eth0``) names an
        # interface, not an exact origin, and the zone text is not part of
        # the validated address.
        raise _reject("endpoint_host")
    literal = _ip_literal(host)
    if literal is None:
        if _NUMERIC_HOST.match(host):
            # Dotted-numeric shorthand that is not canonical IPv4.
            raise _reject("endpoint_host")
        if len(host) > _MAX_HOST or _HOSTNAME.match(host) is None:
            raise _reject("endpoint_host")

    if scheme == "http":
        if literal is None or host != "127.0.0.1" or port is None:
            raise _reject("endpoint_cleartext")

    return ProviderEndpoint(
        scheme=scheme,
        host=host,
        port=port,
        path=_path_prefix(parts.path),
        cleartext=scheme == "http",
    )
