# Isolated Linux account preview fixture

This is an internal test crate, not a dependency or feature of the Kelp
desktop app. It proves parts of the proposed account contract with a
synthetic issuer over IPv4 loopback, never a live service. It does not
implement a production identity provider, enrol users, launch Local chat,
or authorize model traffic. The distributable app remains unchanged.

The native flow binds a short-lived callback before the browser navigates
to the synthetic issuer. It sends a PKCE challenge and checks the returned
state, nonce and signed fixture claims before accepting a session.
Account sign-in and eligibility are distinct: the account-access response
can deny the preview without treating the person as unsigned in.
The synthetic issuer generates a fixture code; this does not test a live
provider's registration, account recovery, or MFA.

Rust owns credentials. An explicit **Remember** operation persists only the
refresh credential and opaque session binding through Linux Secret Service.
**Run only** does not read or write the store and does not replace an older
stored session. Reading a stored refresh credential does not authenticate
an account; this fixture does not implement refresh rotation, server
revocation, or a production cross-process session lock. The native library
can request an OS unlock and its cancellation is cooperative; production
still needs a no-prompt path and durable sign-out when the keyring is down.
There is no plaintext fallback.

The private Linux preview remains no-key for testers, with temporary
Kelp-managed model access. Paying users will bring their own provider key.
Neither key input nor the model gateway is in this crate.

## Inference credential boundary

`src/inference_boundary.rs` is compiled only for tests. It models separate
preview and BYOK authority with invented credentials, an in-memory vault,
and a fake sender. A denied scope or stale session must stop the request
before any vault read or send. Preview authority cannot open the BYOK
vault. For BYOK, only the fake sender's authentication-header parameter
can receive the credential; it is not part of the model request body or
the returned error. The fixture denies a BYOK prompt containing the exact
known canary before either reading the vault or sending the prompt.
If that canary appears in a complete fake reply, the fixture rejects the
output and records that the send already happened. The fake sender records
the authorized operation, model and destination separately from the body
and header.

This is not a live provider client, a stream filter, a product credential
manager, or an integration between sign-in and the preview gateway.
It does not detect arbitrary secrets pasted into chat or prove that the
existing Hosted or Local paths enforce these rules.

## Streamed output boundary

`src/stream_boundary.rs` is also compiled only for tests. It withholds
possible prefixes of one fixed fictional ASCII marker across UTF-8 text
deltas and replaces a complete match with `[filtered]` before emitting
anything to the fake UI, assistant message, or replay log. Ordinary text
streams as soon as it can be classified. Success, cancel, and failure
drop a still-ambiguous trailing prefix and close the stream; a duplicate
terminal event or a late delta has no effect.

This verifies in-memory event delivery for one exact marker. The fixture
does not discover unknown secrets, scan earlier records, or test production
streaming, persistence, or network behavior.

The ignored `stream_boundary::worker_protocol::tests::ignored_isolated_python_worker_round_trip`
test uses a fixed Python fixture in a disposable namespace. It exercises
the v1 pipe protocol through transactional gateway admission and the
Rust filter using two pre-provisioned fictional identities. This test is
separate from the Chromium and Secret Service tests; it does not bind
browser-verified identity to the gateway.

The separate ignored `auth::tests::preview_integration::ignored_isolated_preview_gateway_round_trip`
test joins two synthetic Chromium sign-ins to that pipe in one namespace.
It supplies independently generated inference capabilities from the
issuer's session record, not browser access or refresh tokens. The signed-in
ungranted account must reach worker admission and cause no fake upstream
dispatch; the granted account must stream through the filter and settle
once. An equivalent retry must not dispatch again. A second request is
cancelled after its first partial reply: the worker must report a
cancelled terminal, not success, and an equivalent retry must not
dispatch again. After that same worker exits, the test reopens the first
request's finalized filtered transcript at a cursor and rejects replay
with the wrong scope, including from the signed-in ungranted account.
It does not test live resume, active revocation, crash recovery, or
production account-to-chat integration.

The separate test-only `stream_boundary/replay_journal.rs` writes one
finalized, filtered transcript to a private disposable file. It checks
the trusted account, launch, and request scope and validates the entire
snapshot before returning events after a cursor. Invalid scope, cursor,
or snapshot returns no text; replay never starts a worker. The checksum
detects corruption, not tampering. This fixture neither authorizes a
user nor proves live or crash-durable replay.

## Running the checks

On Linux with cached Cargo dependencies and the libsecret/GLib development
libraries available:

```sh
cargo test --manifest-path desktop/account-preview-fixture/Cargo.toml \
  --locked --offline
```

Browser and native-custody acceptance must run with disposable HOME and
browser profiles, a private loopback-only network namespace, and a separate
session bus and keyring. Do not point native tests at a real keyring, real
issuer, or an ambient display. These are developer commands, not tester
onboarding instructions.

The two explicitly selected acceptance tests are
`auth::tests::ignored_isolated_chromium_round_trip` and
`session::tests::native_secret_service_roundtrip_in_disposable_context`.
Run them separately in a disposable namespace; both use the same
synthetic Secret Service item.
