# Skill contract spec (v1.0)

- **Status:** Accepted, v1.0 — 2026-10-28
- **Issue:** KEL-5 / P0-4 (milestone M1 — Prototype)
- **Normative language:** MUST / MUST NOT / SHOULD per RFC 2119
- **Reference implementation:** `skills/` (loader, meta-schema, five prototype manifests)
- **Contract tests:** `tests/test_skill_loader.py` (`python -m pytest`)

This is the contract between the kernel agent loop (P0-1), the approval gate (P0-3), and every
tool the assistant can call. A skill is a **manifest** plus an **async handler**. Adding one
MUST NOT require editing kernel code.

Surfaces (dashboard, Telegram, the WhatsApp mirror) are adapters over the same contract and are
not defined here.

---

## 1. Scope and non-goals

In scope for v1.0:

- the manifest shape and its validation rules;
- discovery and fail-fast loading;
- installed plugin packages (M4-D): a directory or zip with `manifest.json` + an entry
  module, pinned by SHA-256 digest in `plugins.lock.json` (§15.1);
- input/output JSON-Schema validation;
- declared capabilities (`effects`, scopes, secrets) consumed by P0-3;
- a typed error envelope returned for every invocation;
- the five prototype skills: `web.search`, `github.read`, `github.write`, `docs.answer`, `schedule.create`.

Out of scope (explicitly deferred):

| Deferred | Tracked by |
|---|---|
| Third-party skill signing, trusted publishing, remote registries | M4 (packages + digest pinning landed in KEL-25, §15.1) |
| GitHub write operations beyond approved branch/commit/PR creation (comment, label, merge) | deferred; each needs its own input contract and approval review |
| Shell/`execute` capability | M3 (sandboxing); v1.0 rejects it outright |
| Multi-tool manifests | v1.1 if needed (see §5) |
| Approval UI, policy engine, audit log | P0-3 |
| Streaming, token/turn budgets, usage accounting | P0-1 |
| Real handler bodies for the other prototype skills | this slice ships stubs (§11) |

---

## 2. Invariants

| ID | Invariant |
|---|---|
| I1 | A skill is a directory with `manifest.json` + a handler referenced by `entry`. No kernel edits. |
| I2 | Loading is fail-fast and all-or-nothing: any invalid manifest aborts startup; no partial registry. |
| I3 | Arguments are validated before execution; output is validated after execution. |
| I4 | `invoke()` never raises for skill-level failures; it returns the error envelope in §8. |
| I5 | Read by default. `write` requires approval. `execute` is forbidden in v1.0. |
| I6 | Secrets are referenced by env-var name only; values are resolved at invocation and never logged, never placed in manifests, never echoed in errors. |
| I7 | Manifests are trusted local files. In the explicit standalone plugin surface (never Hosted), installed plugins (M4-D) are pinned by SHA-256 digest in `plugins.lock.json`: a digest or version mismatch aborts that load naming the plugin, and unpinned packages are refused unless `KELP_PLUGINS_ALLOW_UNPINNED=1`. Hosted loads only the release-owned built-in tree with `allow_plugins=False`, so it performs no plugin discovery and reads no plugin path. Remote schema `$ref`s are rejected. |
| I8 | Every handler call has an enforced timeout. |
| I9 | The declared schemas are the whole interface. The kernel MUST NOT special-case skill names. |

---

## 3. Layout and discovery

```
skills/
  manifest.schema.json        # meta-schema for manifests
  loader.py                   # discovery, validation, registry, invoke
  errors.py                   # error types + envelope codes
  context.py                  # SkillContext + ApprovalRequest
  builtin/
    web_search/manifest.json + handler.py
    github_read/…
    github_write/…
    docs_answer/…
    schedule_create/…
```

Rules:

- The loader scans **immediate subdirectories** of the skill root (`skills/builtin` by default).
- Entries starting with `.` or `_` are ignored (packaging and `__pycache__`).
- Every other subdirectory MUST contain `manifest.json`. A stray directory is a startup error.
- The root MUST exist, MUST contain at least one skill, and skill names MUST be globally unique.
- Loading happens once at process start, before the first request. The registry is immutable.

The reference implementation is Python; the contract is language-neutral. If the kernel lands
in another runtime, port the shapes and rules, not the files.

---

## 4. Manifest shape

A complete example (`web.search`, abbreviated schemas):

```json
{
  "manifest_version": "1.0",
  "name": "web.search",
  "version": "0.1.0",
  "description": "Search the public web and return ranked results with titles, URLs, and snippets.",
  "triggers": [
    {
      "kind": "model",
      "description": "Use when the user asks about recent events or external facts.",
      "examples": ["What is the latest GPU cloud pricing?"]
    }
  ],
  "tools": ["web.search"],
  "input_schema": { "type": "object", "additionalProperties": false, "…": "…" },
  "output_schema": { "type": "object", "additionalProperties": false, "…": "…" },
  "permissions": {
    "effects": ["read", "network"],
    "scopes": { "paths": [], "hosts": ["api.tavily.com"], "repos": [] },
    "requires_approval": false,
    "secrets": ["TAVILY_API_KEY"]
  },
  "entry": { "module": "skills.builtin.web_search.handler", "callable": "run" },
  "timeout_ms": 15000,
  "idempotent": true,
  "cost_class": "metered"
}
```

### 4.1 Field reference

| Field | Type | Rules |
|---|---|---|
| `manifest_version` | string | const `"1.0"`. Bumped when the shape changes incompatibly. |
| `name` | string | Dotted namespace, 2+ segments, each `[a-z][a-z0-9_]{1,31}` (2–32 chars). Unique. Equals the primary tool name. |
| `version` | string | SemVer `MAJOR.MINOR.PATCH[-pre][+build]`. |
| `description` | string | 10–500 chars. Written for the model: when to use it, what it returns. |
| `triggers` | array | 1–8 entries. At least one `kind: "model"`. Advisory metadata only (§6). |
| `tools` | array | **Exactly one** name in v1.0, equal to `name`. |
| `input_schema` | object | JSON Schema (Draft 2020-12). Root `type: object`; root `additionalProperties: false`. No remote `$ref`. |
| `output_schema` | object | JSON Schema (Draft 2020-12). Root `type: object`. `additionalProperties: false` strongly recommended. No remote `$ref`. |
| `permissions.effects` | array | Non-empty, unique subset of `read`, `write`, `network`, `execute`. `execute` rejected in v1.0. |
| `permissions.scopes.paths` | array | Workspace-relative globs starting with `${WORKSPACE}/`; no `..`, no backslashes. |
| `permissions.scopes.hosts` | array | Bare lowercase DNS names or a leading `*.` wildcard. No scheme, port, path, or IP literal. |
| `permissions.scopes.repos` | array | `owner/name` (GitHub charset) or `*`. |
| `permissions.requires_approval` | boolean | MUST be `true` for `write` and for non-idempotent skills. |
| `permissions.secrets` | array | Env-var names matching `^[A-Z][A-Z0-9_]{2,63}$`. Never values. |
| `entry.module` | string | Importable dotted Python module. |
| `entry.callable` | string | Name of an **async** function in that module. |
| `timeout_ms` | integer | 100–600000. Enforced per invocation. |
| `idempotent` | boolean | `false` means a retry can duplicate side effects and therefore forces approval. |
| `cost_class` | string | `free` \| `metered` \| `expensive`. Budgeting hint for P0-1/M3. |

Manifest files are capped at 256 KiB. Unknown top-level or nested fields are rejected
(`additionalProperties: false`); the meta-schema is `skills/manifest.schema.json`.

### 4.2 Naming

Names are the model-facing tool identifiers and the registry keys. They MUST be stable: renaming
a skill is a breaking change for prompts, evals, and audit records. Use one namespace segment
per domain (`web.`, `github.`, `docs.`, `schedule.`).

---

## 5. Tools

In v1.0, one skill exposes exactly one model-facing tool, and its name equals `name`. This is
deliberate: approval policy, audit records, and eval fixtures are keyed by tool name, so a 1:1
mapping keeps all three unambiguous.

Skills with several related operations use an **input discriminator** instead of multiple tools
(`github.read` uses `kind: "repo" | "issue" | "pull_request" | "file"`). Multi-tool manifests are
deferred to v1.1; the loader rejects more than one entry today.

---

## 6. Triggers

`triggers` tells the kernel/prompt builder when the skill is worth surfacing. It is **advisory,
never authorization**: no trigger value can widen permissions.

| `kind` | Meaning |
|---|---|
| `model` | Candidate for the LLM tool list (required in v1.0). |
| `schedule` | Reachable from a scheduler-created task. |
| `manual` | Reachable from a UI action (e.g. a document card follow-up). |
| `event` | Reachable from an inbound event (post-prototype). |

`description` is a one-sentence routing hint; `examples` are short user utterances (max 5).
Triggers are not a security boundary and are not validated against user input.

---

## 7. JSON-Schema contract

- Dialect: **Draft 2020-12**. The loader compiles every schema with `check_schema` at startup.
- Root MUST be `type: "object"` for both input and output.
- **Input** MUST set `additionalProperties: false` at the root, so hallucinated or stale
  arguments fail loudly instead of being silently ignored.
- **Output** SHOULD set `additionalProperties: false`; strict output catches handler drift.
- `$ref` MAY point inside the same document (`#/...`). Any non-local reference is rejected at
  load time (no network fetch, no SSRF surface).
- `format` is treated as an annotation: v1.0 does not run a format checker. Do not rely on
  `format` for validation; encode hard constraints as `pattern`/`enum`/bounds.
- Defaults in schemas are documentation only. The runtime does **not** inject them; handlers
  apply defaults.
- Schema validation covers presence, types, bounds, enums, `oneOf`/`anyOf`, and nesting. It does
  not execute custom keywords or remote code.

At runtime:

1. arguments MUST be a JSON object (`Mapping`); anything else is `invalid_arguments`;
2. `input_schema` validation runs before approval, so a malformed call never reaches the gate;
3. `output_schema` validation runs after the handler returns and before the envelope is
   returned;
4. output MUST be a `Mapping` and JSON-serializable.

Error details carry JSON Pointers (`/query`, `/results/0/url`). `""` addresses the root.

---

## 8. Permissions, approval, and secrets

### 8.1 Effects

| Effect | Meaning | v1.0 rule |
|---|---|---|
| `read` | Reads local or remote state. | Allowed. |
| `network` | Egress to a remote host. | Allowed only with a non-empty `hosts` allowlist. |
| `write` | Mutates local or remote state. | Requires `requires_approval: true` **and** a non-empty `paths` or `repos` scope. |
| `execute` | Spawns processes or shells. | **Rejected.** Shell execution is deny-by-default until M3. |

Cross-field rules enforced by the loader:

- `write` ⇒ `requires_approval: true` and at least one path or repo scope;
- `network` ⇒ at least one host;
- `idempotent: false` ⇒ `requires_approval: true`;
- `execute` in `effects` ⇒ manifest rejected.

### 8.2 Scope grammar

| Scope | Accepted | Examples |
|---|---|---|
| `paths` | `${WORKSPACE}/…` glob; no `..`, no `\` | `${WORKSPACE}/var/artifacts/**` |
| `hosts` | lowercase DNS or leading `*.` wildcard; no scheme/port/path/IP | `api.github.com`, `*.example.com` |
| `repos` | `owner/name` or `*` | `Anshieee/kelp` |

Scopes are **declared capability** and are enforced on every invocation (KEL-20). The loader
builds an `InvocationPolicy` from the manifest, resolves `${WORKSPACE}`, and checks the concrete
arguments and handler I/O against these lists before any side effect. A skill that exceeds its
declared scope is denied even if the manifest was valid. See §8.5.

### 8.3 Approval

The loader enforces the `requires_approval` flag, not the policy itself:

1. if the skill requires approval, the loader builds an `ApprovalRequest` and calls the injected
   async hook **before** the handler;
2. no hook configured ⇒ `approval_required` envelope containing the request (handler does not
   run);
3. hook returns `false` **or raises** ⇒ `approval_denied`, fail closed, nothing runs;
4. hook returns `true` ⇒ the handler runs exactly once.

`ApprovalRequest` fields:

| Field | Notes |
|---|---|
| `skill`, `tool` | Registry identity. |
| `arguments` | Exact arguments, available to the gate/UI. |
| `argument_hash` | `sha256:<hex>` of canonical JSON (`sort_keys`, compact separators). |
| `effects`, `scopes` | Copied from the manifest for the policy decision. |
| `manifest_version` | Which contract version produced the call. |
| `requested_at`, `expires_at` | ISO-8601 UTC; default TTL **10 minutes**. |
| `single_use` | Always `true`. Replay is P0-3's responsibility. |

The envelope copy of the approval request (`result["approval"]`) omits raw `arguments`; the
model sees the hash and scope, not the payload. Approval wait time is **not** counted against
`timeout_ms`; the timeout applies to handler execution only.

### 8.4 Secrets

- Manifests list env-var **names** in `permissions.secrets`; values never appear in a manifest.
- The loader resolves only declared names, from the process env or an explicit `secrets`
  mapping passed by the caller (tests, secret manager).
- Handlers read values through `context.secret(name)`. A missing value raises
  `missing_secret` when accessed — configuration problems surface as a typed envelope, not a
  crash, and only if the code path needs the secret.
- The context `repr`/`str` redacts secrets. Error messages and details are scrubbed by replacing
  known values of length ≥ 4 with `[redacted]`. Scrubbing is best-effort; the primary rule is
  that handlers never log arguments or secret values.

### 8.5 Invoke-time enforcement (KEL-20)

`invoke()` re-evaluates policy on **every** call, after argument-schema validation and **before**
the approval hook. The manifest's declared scope is the ceiling: a per-call policy may narrow it,
never widen it.

| Target | Check |
|---|---|
| `paths` | The target is resolved (symlinks first) and must stay inside `${WORKSPACE}` and match a declared prefix. `..` and NUL bytes fail closed. |
| `hosts` | A `kelp-host` argument and every egress request must match an exact declared host or leading `*.` wildcard; scheme, embedded credentials, IP literals, and non-80/443 ports are refused. |
| `repos` | A `kelp-repo` argument must be an exact declared `owner/name`, or the manifest must declare `*`. |
| `effects` | A handler that asks for an effect the manifest did not declare is denied. |

Arguments are typed by the skill, not guessed from their name. The runtime interprets an
input argument only when its `input_schema` property declares one of these `format` values; a
plain `path`, `url`, or `repo` key without a format is opaque data.

| `format` | Scope | Check |
|---|---|---|
| `kelp-path` | `paths` | read target: resolved and inside a declared prefix |
| `kelp-write-path` | `paths` | write target: in scope ⇒ approval, outside ⇒ deny |
| `kelp-host` | `hosts` | http(s) URL or bare host, exact or `*.` wildcard |
| `kelp-repo` | `repos` | exact `owner/name`, or `*` |

An unknown `kelp-*` format is a manifest error, and a typed target with no matching declared
scope is **denied** (fail closed), so a read path cannot slip past an empty `paths` list.
Formats on array `items` and local `$ref` targets are followed; remote references are rejected
at load.

Handlers use the context chokepoints: `read_path` / `write_path`, `check_repo`, and
`context.egress()` for network access. The egress client checks host **and** method (a non-GET
method needs the `write` effect), disables redirects, and caps the response body. Independently,
a ContextVar-scoped socket guard refuses direct `socket`/`urllib`/HTTP-library connections while
a handler runs, so an ignoring handler fails closed. It covers `getaddrinfo`, `gethostbyname`,
`gethostbyname_ex`, `gethostbyaddr`, `create_connection`,
`socket.connect`/`connect_ex`/`sendto`/`sendmsg`, and it propagates into threads and executor
tasks started during the invocation. `connect`/`connect_ex`, and `sendto`/`sendmsg` with an
address, are bound to the IPs resolved for allowed hosts within the current
`EgressClient.request` call; a hostname passed straight to them is refused, because CPython
would resolve it past the guard. If a lookup returns any address
that is not publicly routable (loopback, RFC 1918, link-local such as `169.254.169.254`, CGNAT,
unspecified, or an IPv4-mapped form of those), the whole answer is refused with
`egress:non_public_address` and nothing is recorded. The scope ends when the request returns, so
a thread started inside a transport can no longer resolve, connect or `sendto` afterwards
(`egress:scope_closed`); `send`/`sendall` on a socket it connected during the request are not
intercepted. The guard is cooperative: a raw `_socket` object, a child
process, a C extension calling `connect(2)`, or a thread that was already running before the
invocation and gets work through a queue rather than `submit` is outside its reach and must be
stopped at the deployment boundary. A test scans `skills/builtin` for direct egress imports
(including `from`-imports and aliases) and dynamic imports (`__import__`, `importlib`).

Decisions are `allow` / `require_approval` / `deny`. Only a manifest-level
`requires_approval: true` can produce an approval prompt. A policy `deny` is **terminal**: it has
no approval block and the hook is never called. A per-call policy that asks for approval without
the manifest flag also fails closed.

Every invocation appends one `skill_invoked` audit record with skill name and version, effects,
scope decision, outcome, duration, and an approval argument hash when one exists. Raw arguments,
document/chat text, and secret values are never written. Output-schema failures are audited as
`invalid_output` and are never returned as success.

---

## 9. Handler contract

```python
async def run(arguments: Mapping[str, Any], context: SkillContext) -> Mapping[str, Any]:
    ...
```

- MUST be `async` (`inspect.iscoroutinefunction`); a sync handler fails at load.
- MUST return a JSON-serializable object matching `output_schema`.
- MUST NOT log arguments, secrets, or raw provider payloads. Audit belongs to P0-3.
- MUST NOT perform I/O outside its declared scopes (paths, hosts, repos).
- MUST honour `idempotent`: if `true`, repeating the same call is safe; if `false`, the caller
  must not auto-retry.
- SHOULD raise `SkillHandlerError(code, message, retryable=…, user_fixable=…, details=…)` to
  choose a specific failure; any other exception becomes `handler_error`.
- MUST NOT spawn processes (no `execute` capability exists).
- MAY use `context.workspace_root`, `context.secret`, `context.has_secret`, `context.scrub`.

Handler exceptions never escape `invoke()`; they are converted to envelopes.

---

## 10. Invocation pipeline

```
invoke(tool, arguments)
  ├─ unknown tool                    → unknown_skill
  ├─ arguments is not an object      → invalid_arguments
  ├─ input_schema validation         → invalid_arguments (field + details)
  ├─ invoke-time policy check        → policy_denied (terminal, never approvable)
  ├─ requires_approval?
  │    ├─ no hook                    → approval_required (request attached)
  │    ├─ hook false/raises          → approval_denied
  │    └─ hook true                  → continue
  ├─ handler under timeout
  │    ├─ timeout                    → timeout (retryable only if idempotent)
  │    ├─ SkillHandlerError          → its code
  │    └─ other exception            → handler_error
  ├─ output is object + serializable → else invalid_output
  ├─ output_schema validation        → invalid_output
  └─ success envelope
```

### 10.1 Success envelope

```json
{
  "ok": true,
  "skill": "web.search",
  "tool": "web.search",
  "duration_ms": 412,
  "idempotent": true,
  "output": { "query": "…", "backend": "tavily", "results": [] }
}
```

### 10.2 Error envelope

```json
{
  "ok": false,
  "skill": "schedule.create",
  "tool": "schedule.create",
  "duration_ms": 3,
  "error": {
    "code": "invalid_arguments",
    "message": "Invalid arguments for 'schedule.create': /schedule/expr: '' does not match …",
    "retryable": false,
    "user_fixable": true,
    "field": "/schedule/expr",
    "details": { "errors": [ { "field": "/schedule/expr", "message": "…" } ] }
  }
}
```

| Field | Type | Notes |
|---|---|---|
| `ok` | boolean | Always present. |
| `skill`, `tool` | string | Registry identity; for `unknown_skill` both echo the requested tool. |
| `duration_ms` | integer | Whole pipeline, rounded. |
| `error.code` | string | One of the codes below. |
| `error.message` | string | One plain sentence, no stack trace, no secrets. |
| `error.retryable` | boolean | Safe to retry the same call unchanged? |
| `error.user_fixable` | boolean | Can the person fix it (bad args, denied approval)? |
| `error.field` | string? | JSON Pointer to the first failing field. |
| `error.details` | object? | Structured errors; never raw payloads. |
| `approval` | object? | Present only for `approval_required`. |

| Code | Retryable | User-fixable | Meaning |
|---|---|---|---|
| `unknown_skill` | no | yes | No such tool; the model picked an unknown name. |
| `invalid_arguments` | no | yes | Args failed the input schema. |
| `approval_required` | no | yes | Waiting on a human; retry after approval. |
| `approval_denied` | no | no | A human declined; nothing ran. |
| `policy_denied` | no | no | The concrete call escaped the declared effects/scope. Terminal; never approvable. |
| `invalid_output` | no | no | Handler violated its output schema; a bug. |
| `timeout` | only if the manifest sets `idempotent: true` | no | Handler exceeded `timeout_ms`; side effects may be partial, so a non-idempotent skill is never marked retryable. |
| `handler_error` | no | no | Unhandled handler failure (handler may opt in to retryable). |
| `missing_secret` | no | no | A declared secret is not configured. |
| `not_implemented` | no | no | Prototype stub; the handler is not built yet. |

UI mapping: `message` is the plain-language sentence shown behind "See details" (see
`docs/frontend-scope-simple.md`). Do not show codes to the person.

---

## 11. Startup validation (fail fast)

The loader validates **every** manifest, collects all violations, and raises one
`SkillManifestError`. No registry is returned if anything is wrong, so the process cannot serve
a half-valid tool set.

```
SkillManifestError: 2 invalid skill manifest(s) under /app/skills/builtin
  - schedule.create: /permissions/requires_approval: skills declaring the 'write' effect must set requires_approval=true
  - web.search: /permissions/scopes/hosts/0: 'https://api.tavily.com' must be a bare hostname (no scheme, port, or path)
```

- Each violation names the **skill** and the **JSON Pointer** of the offending field.
- `SkillManifestError.violations` is machine-readable; `.to_dict()` returns
  `{error, root, violations[]}` for CI logs.
- Structural (meta-schema) errors short-circuit semantic checks for that manifest; other
  manifests are still checked so one run reports every problem it can.

### 11.1 Rule index

| Rule | Field | Enforced by |
|---|---|---|
| R1 `manifest.json` exists and is valid JSON | `/` | loader |
| R2 size ≤ 256 KiB | `/` | loader |
| R3 required fields present | `/…` | meta-schema |
| R4 no unknown fields | `/…` | meta-schema |
| R5 name is dotted, lowercase, 2–32 chars/segment | `/name` | meta-schema |
| R6 version is SemVer | `/version` | meta-schema |
| R7 1–8 triggers, valid kinds | `/triggers` | meta-schema |
| R8 at least one `model` trigger | `/triggers` | semantic |
| R9 exactly one tool, equal to `name` | `/tools` | meta-schema + semantic |
| R10 schemas are valid JSON Schema | `/input_schema`, `/output_schema` | `check_schema` |
| R11 schemas have `type: object` roots | `/…_schema/type` | meta-schema |
| R12 no remote `$ref` | `/…_schema/$ref` | loader |
| R13 input schema closed | `/input_schema/additionalProperties` | semantic |
| R14 effects non-empty, unique, valid | `/permissions/effects` | meta-schema |
| R15 `execute` rejected | `/permissions/effects` | semantic |
| R16 `network` needs hosts | `/permissions/scopes/hosts` | semantic |
| R17 `write` needs approval + scope | `/permissions/requires_approval`, `/permissions/scopes` | semantic |
| R18 non-idempotent needs approval | `/permissions/requires_approval` | semantic |
| R19 host/path/repo grammar | `/permissions/scopes/…` | semantic |
| R20 secret names are env vars | `/permissions/secrets/…` | meta-schema + semantic |
| R21 timeout in 100–600000 | `/timeout_ms` | meta-schema |
| R22 cost class enum | `/cost_class` | meta-schema |
| R23 entry module imports | `/entry/module` | loader |
| R24 entry callable exists and is async | `/entry/callable` | loader |
| R25 skill names unique | `/name` | loader |

---

## 12. Prototype skills (Q8 cut)

| Skill | Effects | Approval | Scope | Timeout | Idempotent | Cost | Secrets |
|---|---|---|---|---|---|---|---|
| `web.search` | read, network | no | hosts: `api.tavily.com` | 15 s | yes | metered | `TAVILY_API_KEY` |
| `github.read` | read, network | no | hosts: `api.github.com`; repos: `Anshieee/kelp` | 20 s | yes | free | `GITHUB_TOKEN` |
| `github.write` | write, network | **yes** | hosts: `api.github.com`; repos: `Anshieee/kelp` | 60 s | **no** | free | `GITHUB_TOKEN` |
| `docs.answer` | read | no | paths: `${WORKSPACE}/var/artifacts/**` | 30 s | yes | metered | — |
| `schedule.create` | write | **yes** | paths: `${WORKSPACE}/var/scheduler/**` | 5 s | **no** | free | — |

### 12.1 `web.search`

Read-only web search. Input `{query, max_results?, freshness?}` → `{query, backend, results[]}`
with `title`, `url`, `snippet`, optional `published_at`. Egress is limited to the allowlisted
search host; the backend is swappable by editing the manifest host and the handler, with no
kernel change. Never mutates remote state.

### 12.2 `github.read`

Read-only GitHub access, discriminated by `kind`:

| `kind` | Required extra | Returns |
|---|---|---|
| `repo` | — | `full_name`, `default_branch`, `private`, `html_url`, description, open-issue count |
| `issue` | `number` | number, title, state, labels, body, URL |
| `pull_request` | `number` | number, title, state, merged, head/base, body, URL |
| `file` | `path` (+ optional `ref`) | path, ref, content, encoding, size |

GET-only. No comments, labels, merges, or pushes. The repo allowlist is per-deployment; widening
it is a manifest change and a policy review, not a code change. `GITHUB_TOKEN` is read through
`context.secret` and never logged.

### 12.2.1 `github.write`

Creates a branch, commits one or more UTF-8 file additions/updates, and opens a pull request.
Input names the exact repository, base and branch, PR title/body, and bounded file list; the
handler uses GitHub's Git Data and Pull Requests REST endpoints. The only network host is
`api.github.com`, and the built-in repository scope is `Anshieee/kelp`. The manifest requires
approval before the handler runs. `GITHUB_TOKEN` is read through `context.secret`, never logged,
and excluded from outputs and errors. It does not delete files, merge PRs, comment, or change
labels. Since branch creation and subsequent Git API calls are not transactional, a failed
operation can leave a branch or commit without a pull request.

### 12.3 `docs.answer`

One skill, internal PDF/CSV dispatch (ADR 0001). Input
`{artifact, kind: "pdf"|"csv", question, max_rows?}` where `artifact` is an opaque handle
matching `artifact:<id>`. Output `{answer, artifact:{handle, kind, mime, pages?|rows?},
citations[]}` with page or row locators. Reads only under the artifacts scope; no network.

### 12.4 `schedule.create`

The only write skill in the prototype. Input
`{title, prompt, schedule:{kind:"cron", expr}, timezone, start_at?, end_at?}` → 
`{task_id, status:"scheduled", next_run_at}`. Non-idempotent (a retry creates a second task),
so the manifest forces approval. Writes only under the scheduler scope; the created task feeds
the scheduler surface in P0-2/P0-5.

**Store.** One task per file under `${WORKSPACE}/var/scheduler/<task_id>.json`; the directory
is forced to `0700` (the final directory is chmodded even when it already existed, matching
`var/artifacts`; parent directories are only tightened when created), each file `0600`, and a
write is a temporary file in the same directory followed by `fsync`, `rename`, and a directory
`fsync`. A reader therefore sees the previous document or the complete new one, never a partial
line. A file that fails JSON, schema, cron, or timezone validation is renamed `<name>.bad` at
the next scan; the other tasks still load and boot continues. A file whose `task_id` differs
from its own name is quarantined the same way — only the canonical `task_<id>.json` may define
`<id>`, so a stray copy can never fire or displace the canonical task. Creation is capped by
`KELP_SCHEDULER_MAX_TASKS` (default 200), and `title` / `prompt` are capped at 120 / 2000
characters.

**Cron.** Exactly five fields — minute, hour, day-of-month, month, day-of-week — with `*`,
integers, ranges, lists, steps, and three-letter month/weekday names. Six-field (seconds)
expressions, `@daily`-style shortcuts, and Quartz modifiers (`L`, `W`, `#`, `?`) fail with a
named `CronError`; they are never silently reinterpreted. `next_run_at` is computed in the
task's `zoneinfo` timezone and stored as a UTC instant (`…Z`). A spring-forward wall time fires
once at the first valid instant after the gap; a fall-back wall time that occurs twice fires
only on the first occurrence. `next_run_at` is pure (`expr`, `timezone`, `after`) and is used
by both create and the ticker.

**Runtime.** `chat.scheduler.SchedulerRuntime` owns one daemon tick, started after boot
recovery and stopped before the chat store is closed. A due run more than
`KELP_SCHEDULER_GRACE_SECONDS` (default 3600) late is recorded `missed` and skipped; a fresher
one fires once and its next run is placed after `now`, so a long outage never produces a burst.
A due run whose `end_at` window has already closed is also recorded `missed` and the task is
marked `completed`, so the audit trail explains the absent callback.
State is persisted before the callback runs, which is what makes a restart mid-run idempotent.
`KELP_SCHEDULER_ENABLED=0` disables both the loop and `tick`.

**Audit.** One content-free `schedule_created` row per created task and one `schedule_run` row
per fire, missed window, or expired window (schedule id, run id, actor, cron, timezone,
`scheduled_for`, outcome, duration, cost class). The title and prompt never enter the audit
trail. The server passes its retained `KELP_AUDIT_DIR/audit.jsonl`; a direct store or handler
call with no server trail writes `${WORKSPACE}/var/scheduler/audit.jsonl` instead. That local
file is an intentional fallback sink for callers that bypass the server (tests, embedders,
direct skill calls), stays inside the scheduler write scope, and lives and dies with the
workspace; it is not a second retention row, and production rows are the rotated server log.

---

## 13. Adding a skill

1. Create `skills/builtin/<name>/manifest.json` (copy a prototype manifest, change name,
   schemas, permissions, entry).
2. Create `skills/builtin/<name>/handler.py` with `async def run(arguments, context)`.
3. Add a golden fixture and one negative test per new rule you rely on (see §14).
4. Run `python -m pytest`. If the loader rejects the manifest, the error names the field.
5. No kernel, loader, or policy edits. If you need one, the contract is missing something —
   change this spec first.

---

## 14. Tests

- **Golden fixture:** `tests/fixtures/skills/golden/manifest.json` loads and invokes cleanly.
- **One negative test per rule** R1–R25 in `tests/test_skill_loader.py`, asserting the field
  pointer in the startup error.
- **Runtime tests:** success, unknown skill, bad args, unknown arg, non-object args, approval
  required / denied / hook failure / approved execution, timeout, handler exception, invalid
  output, non-object output, secret scrubbing, context redaction.
- **Built-ins:** all five load, network skills are allowlisted, the three read-only skills
  declare no `write`, and stubs return `not_implemented` (including argument validation before
  the stub).
- Every new skill PR MUST include its contract tests. CI wiring is a separate M0 task.

Run:

```bash
python -m pytest
```

---

## 15. Change control

- `manifest_version` is `1.0` for this shape. Incompatible changes bump it and require a
  loader migration path; additive optional fields MAY stay in `1.x`.
- `error.code` values are a closed set (`skills/errors.py::ERROR_CODES`). Adding one requires
  updating the table in §10.2, the frontend mapping, and the tests.
- Changing approval semantics, scope grammar, or the single-tool rule requires an ADR and a
  spec revision — not just a loader edit.

### 15.1 Plugin packages (M4-D, KEL-25)

A **plugin package** is a directory or a `.zip` archive containing `manifest.json` at its root
plus the module named by `entry.path`. Plugins use the same manifest shape, meta-schema,
semantic rules, and invocation pipeline as built-ins, with three differences:

**Hosted boundary.** `chat.server.build_app`, `serve`, and `main --check` call
`SkillRegistry.load(DEFAULT_SKILL_ROOT, allow_plugins=False)`. That flag is a runtime
capability, not a path filter: discovery is skipped outright, `plugin_root` is `None`, both
facts survive `reload`, and `RegistryToolExecutor` checks the capability before
`find_pinned_plugin`. Hosted therefore reads no plugin root, lock, or package, never searches
a catalog for an unknown model tool, and has no install or approval path. A non-built-in
`KELP_SKILL_ROOT` is refused with the fixed `hosted_skill_root_refused` code before state
directories or locks are created. The plugin rules below describe explicit standalone
in-process use only; they are not a sandbox and are not enabled by Hosted configuration.

- `entry.path` is a package-relative POSIX path (for example `"handler.py"`). It is an additive
  optional field; `manifest_version` stays `1.0`. The value is normalized before lookup
  (`./handler.py` and `handler.py` are the same entry), and `..`, absolute paths, backslashes,
  and characters outside `A-Z a-z 0-9 . _ -` are rejected. Built-ins keep using `entry.module`,
  and a plugin manifest that sets `entry.module` is rejected: installed code is imported by
  file path, so the loader never mutates `sys.path`.
- The permission, timeout, secret, and `execute`-rejection rules are unchanged. `execute` is
  still forbidden for plugins; there is no sandbox exception.
- A plugin cannot shadow a built-in. Boot fails naming both the built-in directory and the
  package origin, and the CLI refuses the install up front.

Layout and pinning:

```
var/plugins/                      # KELP_PLUGIN_ROOT (standalone default)
  plugins.lock.json               # pins: {name: {name, version, digest}}
  plugins.echo/                   # installed package (or plugins.echo.zip)
    manifest.json
    handler.py
var/skill-store/                  # KELP_PLUGIN_STORE (standalone catalog default)
  plugins.echo/                   # package and matching plugins.lock.json pin
  plugins.lock.json
```

`python -m skills.cli install <package>` validates the package, copies it into a staging path
under the plugin root, re-checks the staged digest, and only then swaps it into place and pins
`{name, version, digest}` in `plugins.lock.json` (atomic write, sorted). A failed `--force`
install leaves the previous package and pin untouched. `uninstall <name>` removes the package
and its pin; `list` prints version, digest, and pin status, where a pin only counts as matching
when both the digest and the manifest version agree. The CLI is a **deploy-time operator
tool**: it is not registered as a skill and MUST NOT be reachable from chat or the model.

**Digest.** SHA-256 over the sorted file set, framed per entry as
`relpath`, NUL, four-digit octal permission bits, NUL, then the 32-byte SHA-256 of the content.
`__pycache__` directories and `*.pyc`/`*.pyo` files are excluded so caches never alter the pin.
The digest therefore covers every code and manifest byte; changing one byte changes the digest.
Excluded cache bytes are also never imported: both install and boot write a private tree from
the digest-covered entry set and import from that tree, so a planted `.pyc` that matches the
source's mtime and size cannot execute.

**Boot rules (fail fast, I2).** When an explicit standalone registry enables plugins, installed
packages are discovered after built-ins, in sorted order. A package is refused when:

- its total uncompressed content exceeds **8 MiB** or it has more than **4096** entries;
- it contains `..` segments, absolute paths, backslashes, symlinks (directories or zip members),
  duplicate zip member names, or member names outside `A-Z a-z 0-9 . _ -`;
- its manifest is structurally or semantically invalid, including any `execute` effect;
- its entry path is missing, escapes the package, or fails to import as an async callable;
- its name is absent from `plugins.lock.json` (unless `KELP_PLUGINS_ALLOW_UNPINNED=1`);
- its name matches a built-in or an earlier package;
- its computed digest or manifest version differs from the pin — startup aborts with an error
  that names the plugin, both digests, and the package path.

Packages are unpacked/rebuilt into a temporary directory for import only; that directory is
never added to `sys.path`, and the module is registered under a digest-derived
`_kelp_plugin_*` name. Because the package root is never placed on `sys.path`, the entry module
must be self-contained; plain `import sibling` statements inside a plugin are not supported.

**Contract tests.** `tests/test_plugins.py` exercises the CLI, pinning, boot refusal, package
safety, planted-cache regression, and the no-`sys.path` guarantee (35 cases when this section
was written). Keep that count in sync with §16 when cases are added.

### 15.2 Local plugin store and approved installation (KEL-30, standalone only)

`KELP_PLUGIN_STORE` selects a local catalog directory (default `var/skill-store`) for an
explicit standalone registry. Catalog packages use the same directory/zip format as installed
plugins and MUST have a matching `plugins.lock.json` pin. The catalog is local-only: no remote
registry lookup or network fetch is performed. Seed or update the catalog with
`python -m skills.cli install <package> --root <catalog>`; this validates, copies, and pins the
package just like an installation. Hosted never reads this variable or the catalog.

When a standalone registry with plugin capability requests a tool absent from the loaded
registry, the executor looks for an exactly named package with a valid manifest and matching
digest and version pin in the catalog.
If none exists, normal `unknown_skill` behavior is unchanged. If one exists, the executor submits
a `skill.install` request to the existing approval hook, including the skill name, version, and
digest and limiting the declared write scope to the configured plugin root. It MUST NOT install
or import the package before approval. A denial or failed approval is terminal for that request;
no package is copied. On approval, the executor installs through `skills.cli.install_registered`,
which revalidates and digest-pins the package, then reloads a fresh validated registry snapshot
through `skills.loader`; the original model call can then execute through the ordinary
schema, policy, and approval pipeline. This is a one-tap install flow, not a bypass of the
package's own invocation approval requirements.

The local store is a trust boundary: catalog packages must be vetted before being pinned. The
approval screen confirms the exact package digest but does not replace operator review or
sandboxing. Installation remains unavailable when no approval hook is configured, and the
Hosted composition never reaches this flow: its registry has `allow_plugins=False`, so the
capability check returns before any catalog lookup and no approval is requested.

---

## 16. Implementation status

| Piece | Status |
|---|---|
| Meta-schema + fail-fast loader + registry | done (`skills/loader.py`, `skills/manifest.schema.json`) |
| Typed envelopes, timeout, approval hook, secret scrubbing | done |
| Five prototype manifests | done, loader-valid |
| Handlers | `github.write` implemented; other four are **stubs** raising `not_implemented` |
| Kernel integration (tool list, mid-stream calls) | P0-1 |
| Policy engine, approval UI, audit log | P0-3 |
| Contract tests | done (60 tests, offline) |
