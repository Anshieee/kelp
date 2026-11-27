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
