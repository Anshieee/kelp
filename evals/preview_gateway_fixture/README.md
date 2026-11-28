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

## Same-key replay and expiry

Inside `Gateway.reserve`, after the credential, grant, pause and price checks,
and inside the same `BEGIN IMMEDIATE` transaction, an existing
`(account_id, request_id)` row is resolved before the opportunistic expiry
sweep and before any candidate allocation. `BEGIN IMMEDIATE` serializes
same-key writers, so this lookup is the dedup linearization point; the
`UNIQUE (account_id, request_id)` constraint remains as defense.

A changed payload for the same request id returns `conflict` with the
committed row state and rolls back, so it persists no sweep or other side
effect. An equivalent replay of a still-live reserved, settled, dispatched,
uncertain or released row returns `duplicate` with that committed state. If
the existing row is still `reserved` but expired at the sampled clock, the
replay releases only that owned row and commits before returning `duplicate`
with `state="released"`. The returned state, durable row and held budget
therefore agree, and the released tombstone cannot be redispatched. Unrelated
expired holds are left untouched by that replay. A genuinely new request id
sweeps expired holds provisionally inside the same transaction as its candidate
insert, so the admission's monetary checks and request-count probe see freed
slots and budget. That sweep persists only if the replacement admission
commits; a denial, an insert conflict, or a store fault after the insert rolls
back every swept row, restoring its state and timestamps and both held
counters. The equivalent-retry release above is separate because it commits
its own row without allocating a candidate.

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

## Fixture revocation operator

`revoke_worker.py` is a separate one-shot test process. It is not a
management command on the inference worker's stdin, not an authenticated
management endpoint, and not wired into Kelp desktop or chat. It accepts
exactly one bounded request frame from stdin followed by immediate EOF:

```json
{"v":1,"op":"revoke","account_id":"84a0fe28-a0f3-47d8-b220-11ad5cabaf95"}
```

The account id must already be the canonical lowercase UUID of a synthetic
account supplied by the trusted harness. The process takes no arguments,
environment, path, secret or socket input, never reads a credential, and
never provisions a store. It loads the shared frame limit and canonical
account helper from the sibling `stream_worker.py` by absolute path; it
never imports through the current directory or `sys.path`, does not load
`gateway.py`, and does not add an operation to the inference worker. It
requires the existing `preview-worker.sqlite3`
in its trusted current directory to be a private regular file owned by the
same UID; symlinks, group- or other-accessible modes, and a missing file are
refused. It opens the database with SQLite URI `mode=rw` and a bounded busy
timeout, so it can never create the file. These are fixture hygiene checks,
not a same-UID adversary boundary.

The operator also pins its own connection to `PRAGMA synchronous = FULL`
before `BEGIN IMMEDIATE` and reads the numeric pragma back, refusing with
no acknowledgement unless it is `2`. This removes dependence on a host
SQLite build's default synchronous level. It does not provide a
crash-proof or power-loss-proof guarantee: durability still depends on the
OS, filesystem and storage honoring flushes, and on the process surviving
the interval between `COMMIT` returning and the acknowledgement write.

A subprocess test also converts a completed fixture store to a DELETE
(rollback) journal, holds a read transaction, and runs the operator. The
reader's shared lock lets the writer begin and apply its UPDATE, but the
commit cannot acquire the exclusive lock before the bounded busy timeout;
the operator exits nonzero with no acknowledgement and the store keeps its
prior rows. Releasing the reader is the positive control: the same bounded
operator then commits and emits the exact frame above.

Inside one `BEGIN IMMEDIATE` transaction it executes one
`UPDATE accounts SET credential_revoked = 1 WHERE account_id = ?` and
changes nothing else. The update is idempotent and must match exactly one
row. Success is acknowledged only after `COMMIT` returns and the connection
is closed, with exactly this frame on stdout, exit status 0 and empty
stderr:

```json
{"v":1,"type":"revocation","code":"committed","account_id":"84a0fe28-a0f3-47d8-b220-11ad5cabaf95"}
```

Any malformed, duplicate-key, additional-field or trailing-byte input, an
unknown non-canonical or missing target, an unprepared or non-private store,
a failed transaction, or a failed acknowledgement write exits nonzero with
no stdout or stderr acknowledgement and no diagnostic dump. In particular,
closing the acknowledgement pipe after the commit leaves the caller
unconfirmed even though denial is already durable; that is not a retry grant
and must not be turned into a fake success. The tests also confirm that an
inference frame sent to this operator and a management frame sent to the
inference worker are both refused, and that the unrelated account keeps its
prior denial reason. Run the worker and operator contract tests with:

```sh
python3 -B -m unittest discover -s evals/preview_gateway_fixture \
  -p 'test_stream_worker.py' -v
```
