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

## Free-only request ceilings

`allow_positive_prices=False` is free-only mode. A zero price reserves zero
monetary units, so spend limits cannot bound the call count. Free-only mode
therefore requires both `free_account_request_limit` and
`free_global_request_limit` as explicit positive exact integers (booleans and
non-integers are rejected) no greater than `2**63 - 2`. Supplying only one cap,
or supplying either cap with `allow_positive_prices=True`, raises `ValueError`
instead of half-applying a policy. Paid mode is unchanged.

Inside `Gateway.reserve`, after duplicate/conflict handling and the monetary
checks, and before the commit of the existing `BEGIN IMMEDIATE` transaction,
the gateway counts committed request rows that are not `released`. That count
includes the just-inserted candidate and covers `reserved`, `dispatched`,
`settled` and `uncertain` rows. A `released` row is the only row that frees a
request slot, because release happens only before dispatch. Each count stops
after `limit + 1` matching rows, so the probe's returned count is bounded by
the configured cap rather than the total store size. A count above either
ceiling denies the reservation with the single fixed reason
`request_limit_exceeded` and rolls back the candidate, leaving no request row
and no upstream call. Equivalent retries and
conflicting request ids still return `duplicate` or `conflict` at the ceiling
instead of creating new work, and a zero-unit settlement or a reconciliation to
zero still consumes its slot. Request rows are persisted, so a reopened gateway
with the same limits counts prior admissions and denials identically.

The limits are constructor policy fixed for the lifecycle of one fixture
database; they are not persisted in the database, reopening with different
limits is not guarded, and the fixture promises no behavior for that case. The
ceilings are not a time-window or concurrency rate limit, do not bound the
number of dispatches already admitted under an earlier policy, and do not
enforce an upstream route. This remains a trial-sized offline proof, not a
production quota service.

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

## Revocation boundary

The SQLite fixture can revoke a provisioned synthetic capability in its
authority store. Recreating `Gateway` over the same store and synthetic
HMAC key must preserve denial. A revocation committed before dispatch
prevents a new dispatch commit for that authority. A dispatch that won
the transaction ordering may still reach the upstream or settle; neither
revocation nor cancellation can unsend accepted bytes. The in-process
test does not add an administrative command to the worker's inference pipe.

Local sign-out and worker shutdown do not revoke remote authority. In a
future production design, a separately authorized management operation
must target a specific capability generation by a non-bearer identifier.
An acknowledgement must identify that operation and target and confirm
durable denial at the authority store. Receipt, queueing, or local exit is
not confirmation. Timeout, disconnect, a malformed or mismatched reply,
an unknown target, or an uncertain store result must remain unconfirmed:
block local reuse across restarts and retry idempotently, or reconcile
through an authorized status path. A retained remote capability might
remain usable until denial commits. Publish only fixed outcomes, counts
and safe correlation metadata, not credentials, prompts, raw frames,
exceptions, or database and WAL contents.
