# Synthetic preview gateway proof

This fixture tests admission and spending against disposable SQLite state.
It calls a test-supplied fake upstream in-process. It is not an HTTP service,
does not perform account sign-in, and is not wired into Kelp desktop or chat.
It must not be used with real credentials or an external provider.

The proof covers a synthetic signed-in identity with and without an active
grant, revocation and pause between reservation and dispatch, account and
global spend limits, and at-most-one dispatch for a request key. An
undispatched reservation may expire. If a dispatched result is uncertain,
its conservative cost bound continues to count against the budget.

```sh
python3 -B -m unittest discover -s evals/preview_gateway_fixture \
  -p 'test_gateway.py' -v
```

A passing fixture does not establish production readiness, provider
retention, live model pricing, streamed transport correctness, or safety
under an externally shared database. The live OpenRouter trial is separate,
as is the later fake-tool workflow. Paid bring-your-own-key onboarding is
outside this proof.

## Offline stream worker

`stream_worker.py` is a test subprocess, not a gateway listener. It
accepts invented session bindings once over a private input pipe, uses
the existing SQLite reserve/claim path, and sends framed deltas from a
counted fake upstream. The harness can release or cancel the fake stream
after its first partial reply. Only committed settlement produces a
successful terminal frame; cancelled or incomplete work stays charged
conservatively. Keep the worker's frames on the fixture pipes, not in
operator logs. The fake marker in its deltas is input for a later
downstream filter test.

Run both the standalone accounting tests and the worker contract tests
offline in a disposable working directory/network namespace:

```sh
python3 -I -B -m unittest discover -s evals/preview_gateway_fixture \
  -p 'test_*.py' -v
```

The worker does not sign anyone in, validate a remote issuer, filter live
streams, or make any network request. The combined browser-to-gateway
acceptance test is separate.
