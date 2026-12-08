// Local developer mode seam: the webview may not guess which backend it is
// talking to. Rust's `bridge_backend` answers with the literal "hosted" or
// "local"; anything else is a hard error. Only a confirmed "hosted" unlock
// bearer sign-in/out, the Computer viewer, and the debug computer card.
//
// `useChat` is mounted unmodified through the existing Node/React hook seam:
// the loader below maps `@tauri-apps/api/core` and `@tauri-apps/api/event` to
// data-URL stubs that delegate to per-test handlers, so the real bridge.ts
// argument shapes and the hook's state machine are what runs here. The
// React-test-renderer cannot render App.tsx's JSX in Node, so the App-level
// mounts (sign-in dialog, Computer pane/tab, debug card listener) are pinned
// by source assertions, the same seam bearer_persistence.test.mjs uses.

import { register } from "node:module";
import { describe, it, before, afterEach } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

// React 19 strips `act` from the production bundle. Pin the dev/test bundle
// before any react import below.
process.env.NODE_ENV = "test";

const CORE_STUB = `export async function invoke(command, args) {
  const handler = globalThis.__KELP_INVOKE__;
  if (!handler) throw new Error("no invoke stub installed");
  return handler(command, args);
}`;

const EVENT_STUB = `export async function listen(name, handler) {
  const record = globalThis.__KELP_LISTEN__;
  if (record) record(name, handler);
  return () => {};
}`;

const LOADER = `
const stubs = {
  "@tauri-apps/api/core": ${JSON.stringify(CORE_STUB)},
  "@tauri-apps/api/event": ${JSON.stringify(EVENT_STUB)}
};
export async function resolve(specifier, context, next) {
  const stub = stubs[specifier];
  if (stub) {
    return { shortCircuit: true, url: "data:text/javascript," + encodeURIComponent(stub) };
  }
  if (
    (specifier.startsWith("./") || specifier.startsWith("../")) &&
    typeof context.parentURL === "string" &&
    !/\\.[a-zA-Z]+$/.test(specifier)
  ) {
    return { shortCircuit: true, url: new URL(specifier + ".ts", context.parentURL).href };
  }
  return next(specifier, context);
}`;

register("data:text/javascript," + encodeURIComponent(LOADER));

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

if (typeof globalThis.window === "undefined") {
  globalThis.window = {
    // isTauri() checks for this key; the IPC modules are stubbed above.
    __TAURI_INTERNALS__: {},
    addEventListener() {},
    removeEventListener() {},
  };
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

/** A promise plus its settle functions, for holding one IPC answer open. */
function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

let React;
let TestRenderer;
let useChat;
let parseBackendMode;

before(async () => {
  React = await import("react");
  TestRenderer = await import("react-test-renderer");
  ({ useChat } = await import("../src/useChat.ts"));
  ({ parseBackendMode } = await import("../src/bridge.ts"));
});

afterEach(() => {
  globalThis.__KELP_INVOKE__ = () => {
    throw new Error("invoke called after teardown");
  };
});

function Probe({ hook }) {
  hook.current = useChat();
  return null;
}

/**
 * An invoke fake that records every command and dispatches on it. A handler
 * that throws is rethrown to the bridge exactly as a Rust `Result::Err`
 * rejects the webview promise (a plain object in this codebase's shape).
 */
function installInvoke(handlers) {
  const calls = [];
  let hosted = false;
  let generation = 1n;
  let authAttempt = 0;
  globalThis.__KELP_INVOKE__ = async (command, args) => {
    calls.push({ command, args });
    if (command === "bridge_hosted_session_generation") {
      assert.equal(hosted, true, "only confirmed Hosted mode queries generation");
      return { generation: String(generation) };
    }
    if (/^bridge_(?:api|open_stream|close_stream)$/.test(command)) {
      if (!hosted) {
        assert.equal(Object.hasOwn(args, "expectedGeneration"), false, "Local IPC is untagged");
      } else if (args.expectedGeneration !== String(generation)) {
        throw { status: 409, code: "hosted_session_changed", message: "The hosted session changed.", retryable: false };
      }
    }
    const handler = handlers[command];
    if (handler === undefined) {
      throw { status: 0, code: "unexpected_command", message: `unexpected ${command}`, retryable: false };
    }
    if (command === "bridge_sign_out") {
      authAttempt++;
      generation++;
    }
    const attempt = command === "bridge_sign_in" ? ++authAttempt : null;
    const result = typeof handler === "function" ? await handler(args, calls) : handler;
    if (command === "bridge_backend") hosted = result === "hosted";
    if (command === "bridge_sign_in" && result?.ok === true) {
      if (attempt !== authAttempt) throw { status: 409, code: "sign_in_superseded", retryable: false };
      return { ok: true, generation: String(++generation) };
    }
    return result;
  };
  return calls;
}

/** Route `bridge_api` by "METHOD /path" (query string ignored for lookup). */
function apiRoutes(routes) {
  return (args) => {
    const exact = `${args.method} ${args.path}`;
    const bare = exact.split("?")[0];
    const route = routes[exact] ?? routes[bare];
    if (route === undefined) {
      throw { status: 404, code: "not_found", message: `no stub for ${exact}`, retryable: false };
    }
    // A handler is invoked with the bridge arguments; a plain value is returned
    // as the command result.
    return typeof route === "function" ? route(args) : route;
  };
}

async function mountHook() {
  const hook = { current: null };
  const renderer = { current: null };
  await TestRenderer.act(async () => {
    renderer.current = TestRenderer.create(React.createElement(Probe, { hook }));
    await tick();
  });
  return { hook, renderer };
}

async function flush() {
  await TestRenderer.act(async () => {
    await tick();
  });
}

async function waitFor(predicate, label) {
  for (let i = 0; i < 200; i++) {
    if (predicate()) return;
    await flush();
  }
  throw new Error(`timed out waiting for ${label}`);
}

async function callHook(fn) {
  let result;
  await TestRenderer.act(async () => {
    result = await fn();
  });
  return result;
}

async function unmount(handle) {
  await TestRenderer.act(async () => {
    handle.renderer.current.unmount();
  });
}

const THREAD = { id: "t1", title: "One", updated_at: new Date().toISOString() };

describe("parseBackendMode", () => {
  it("accepts only the two contract literals", () => {
    assert.equal(parseBackendMode("hosted"), "hosted");
    assert.equal(parseBackendMode("local"), "local");
    for (const value of ["Hosted", "LOCAL", "local ", "", "staging", null, undefined, 0, 1, {}, ["hosted"]]) {
      assert.equal(parseBackendMode(value), null, `rejected ${JSON.stringify(value)}`);
    }
  });
});

describe("useChat mode gating", () => {
  it("hosted: looks up the mode before any chat call, then signs in normally", async () => {
    const calls = installInvoke({
      bridge_backend: "hosted",
      bridge_api: apiRoutes({
        "GET /api/threads": { threads: [THREAD] },
      }),
      bridge_sign_in: { ok: true },
    });

    const handle = await mountHook();
    await waitFor(() => handle.hook.current.phase === "ready", "hosted ready");
    assert.equal(handle.hook.current.mode, "hosted");
    assert.equal(handle.hook.current.threads.length, 1);

    // The explicit mode lookup is the very first IPC call; nothing chat-shaped
    // runs before it.
    assert.deepEqual(
      calls.map((call) => call.command).slice(0, 3),
      ["bridge_backend", "bridge_hosted_session_generation", "bridge_api"],
    );

    const signedIn = await callHook(() => handle.hook.current.signIn("owner-bearer"));
    assert.equal(signedIn, true);
    const signInCall = calls.find((call) => call.command === "bridge_sign_in");
    assert.ok(signInCall, "hosted sign-in reached the bridge");
    assert.deepEqual(signInCall.args, { bearer: "owner-bearer", deviceLabel: "Kelp desktop" });

    // A hosted 401 after a successful sign-in may still prompt for a bearer:
    // the App mounts its dialog for phase "signed-out".
    await unmount(handle);
  });

  it("hosted: a 401 moves to signed-out and sign-in stays available", async () => {
    const calls = installInvoke({
      bridge_backend: "hosted",
      bridge_api: () => {
        throw { status: 401, code: "unauthorized", message: "Sign in again.", retryable: false };
      },
      bridge_sign_in: { ok: true },
    });

    const handle = await mountHook();
    await waitFor(() => handle.hook.current.phase === "signed-out", "hosted signed-out");
    assert.equal(handle.hook.current.mode, "hosted");

    const signedIn = await callHook(() => handle.hook.current.signIn("owner-bearer"));
    assert.equal(signedIn, true);
    assert.ok(calls.some((call) => call.command === "bridge_sign_in"));
    await unmount(handle);
  });

  it("hosted: a successful Retry refresh does not skip the sign-in dialog", async () => {
    let unauthorized = true;
    const calls = installInvoke({
      bridge_backend: "hosted",
      bridge_api: () => {
        if (unauthorized) {
          throw { status: 401, code: "unauthorized", message: "Sign in again.", retryable: false };
        }
        return { threads: [THREAD] };
      },
      bridge_sign_in: { ok: true },
    });

    const handle = await mountHook();
    await waitFor(() => handle.hook.current.phase === "signed-out", "hosted signed-out");

    // The server session recovers, but a Retry/background refresh must not
    // mark the UI ready behind the sign-in dialog: only the explicit sign-in
    // path restarts the session and moves it to ready.
    unauthorized = false;
    assert.equal(await callHook(() => handle.hook.current.refreshThreads()), true);
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.threads.length, 1);

    assert.equal(await callHook(() => handle.hook.current.signIn("owner-bearer")), true);
    assert.equal(handle.hook.current.phase, "ready");
    assert.ok(calls.some((call) => call.command === "bridge_sign_in"));
    await unmount(handle);
  });

  it("local: reads chat without auth, and refuses the hosted sign-in/out and debug card", async () => {
    const calls = installInvoke({
      bridge_backend: "local",
      bridge_api: apiRoutes({
        "GET /api/threads": { threads: [THREAD] },
        "GET /api/threads/t1": {
          ok: true,
          thread: THREAD,
          messages: [],
          last_seq: 0,
          has_more: false,
        },
      }),
      bridge_open_stream: () => undefined,
      bridge_close_stream: () => undefined,
      bridge_sign_in: { ok: true },
      bridge_sign_out: { ok: true },
    });

    const handle = await mountHook();
    await waitFor(() => handle.hook.current.phase === "ready", "local ready");
    assert.equal(handle.hook.current.mode, "local");
    assert.equal(handle.hook.current.threads.length, 1);
    assert.equal(handle.hook.current.failure, null);

    // Local chat/read stays on the same IPC path as hosted.
    await callHook(() => handle.hook.current.openThread("t1"));
    await waitFor(() => handle.hook.current.activeId === "t1", "local thread open");
    assert.ok(
      calls.some(
        (call) => call.command === "bridge_open_stream" && call.args?.threadId === "t1",
      ),
      "Local still opens the chat stream",
    );

    // Debug computer cards are hosted-only; the fixture cannot fabricate one.
    assert.equal(handle.hook.current.injectComputerCard(), false);
    assert.equal(handle.hook.current.messages.length, 0);

    // Hosted auth endpoints are never invoked from this UI in Local mode.
    assert.equal(await callHook(() => handle.hook.current.signIn("pasted-key")), false);
    assert.equal(await callHook(() => handle.hook.current.signOut()), false);
    assert.equal(calls.some((call) => call.command === "bridge_sign_in"), false);
    assert.equal(calls.some((call) => call.command === "bridge_sign_out"), false);
    // A refused sign-out is a no-op, not a warning or a pending receipt: Local
    // has no hosted session whose revocation could be unconfirmed.
    assert.equal(handle.hook.current.signOutNotice, null);
    assert.equal(handle.hook.current.signOutPending, false);
    // Refusing sign-in reports a safe failure, not a credential prompt.
    assert.equal(handle.hook.current.failure?.code, "auth_unavailable");
    assert.equal(handle.hook.current.phase, "ready");
    // Its reads still work: Local isolation is untouched by the Hosted gate.
    assert.equal(await callHook(() => handle.hook.current.refreshThreads()), true);
    assert.equal(handle.hook.current.phase, "ready");
    // A direct signOut() call on Local bails before touching the active chat:
    // the thread stays open and no stream is torn down. Only a confirmed
    // hosted backend may clear that state.
    assert.equal(handle.hook.current.activeId, "t1");
    assert.equal(handle.hook.current.messages.length, 0);
    assert.equal(
      calls.some((call) => call.command === "bridge_close_stream"),
      false,
      "Local signOut must not close the chat stream",
    );
    // Approval decisions are hosted-only; the Local sidecar denies them, so a
    // stale approval card cannot send a decision through the bridge.
    await callHook(() => handle.hook.current.decide("approval-1", "approve"));
    assert.equal(
      calls.some(
        (call) =>
          call.command === "bridge_api" &&
          String(call.args?.path).startsWith("/api/approvals"),
      ),
      false,
    );
    await unmount(handle);
  });

  it("local: a 401 never becomes a bearer prompt", async () => {
    installInvoke({
      bridge_backend: "local",
      bridge_api: () => {
        throw { status: 401, code: "unauthorized", message: "Not signed in.", retryable: false };
      },
      bridge_sign_in: { ok: true },
    });

    const handle = await mountHook();
    await waitFor(() => handle.hook.current.phase === "error", "local 401 error");
    assert.equal(handle.hook.current.mode, "local");
    assert.notEqual(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.failure?.status, 401);
    await unmount(handle);
  });

  it("unknown literal: errors out before any chat call instead of defaulting to hosted", async () => {
    const calls = installInvoke({ bridge_backend: "staging" });

    const handle = await mountHook();
    await waitFor(() => handle.hook.current.phase === "error", "unknown mode error");
    assert.equal(handle.hook.current.mode, null);
    assert.equal(handle.hook.current.failure?.code, "unknown_backend_mode");
    assert.deepEqual(calls.map((call) => call.command), ["bridge_backend"]);

    // Programmatic calls cannot get around the disabled New chat/composer:
    // with no confirmed mode every chat action is a no-op, not a guess.
    await callHook(() => handle.hook.current.openThread("t1"));
    await callHook(() => handle.hook.current.newChat());
    assert.equal(await callHook(() => handle.hook.current.send(null, "hello")), "blocked");
    await callHook(() => handle.hook.current.stop());
    await callHook(() => handle.hook.current.retry());
    await callHook(() => handle.hook.current.decide("a1", "approve"));
    assert.deepEqual(
      calls.map((call) => call.command),
      ["bridge_backend"],
      "unknown mode issues no chat or auth IPC",
    );
    assert.equal(handle.hook.current.activeId, null);
    assert.equal(handle.hook.current.failure?.code, "unknown_backend_mode");

    // Sign-in on an unknown mode declines without replacing the lookup error.
    assert.equal(await callHook(() => handle.hook.current.signIn("pasted")), false);
    assert.equal(handle.hook.current.failure?.code, "unknown_backend_mode");
    assert.equal(calls.some((call) => call.command === "bridge_sign_in"), false);
    // Sign-out declines too: with no confirmed hosted backend there is no
    // session to end and no receipt to interpret.
    assert.equal(await callHook(() => handle.hook.current.signOut()), false);
    assert.equal(handle.hook.current.signOutNotice, null);
    assert.equal(handle.hook.current.signOutPending, false);
    assert.equal(calls.some((call) => call.command === "bridge_sign_out"), false);
    await unmount(handle);
  });

  it("lookup rejection: errors out instead of defaulting to hosted", async () => {
    const calls = installInvoke({
      bridge_backend: () => {
        throw new Error("backend mode unavailable");
      },
    });

    const handle = await mountHook();
    await waitFor(() => handle.hook.current.phase === "error", "lookup rejection error");
    assert.equal(handle.hook.current.mode, null);
    assert.equal(handle.hook.current.failure?.code, "unknown_backend_mode");
    assert.deepEqual(calls.map((call) => call.command), ["bridge_backend"]);

    // Retry re-asks Rust for the mode rather than starting chat blind.
    const retryCalls = installInvoke({
      bridge_backend: () => {
        throw { status: 0, code: "no_bridge", message: "The desktop shell is not running.", retryable: false };
      },
    });
    assert.equal(await callHook(() => handle.hook.current.refreshThreads()), false);
    assert.equal(handle.hook.current.failure?.code, "no_bridge");
    assert.equal(handle.hook.current.mode, null);
    assert.equal(handle.hook.current.phase, "error");
    assert.deepEqual(retryCalls.map((call) => call.command), ["bridge_backend"]);

    // Controlled recovery: the next explicit lookup answers exactly "local"
    // and the thread list succeeds. Retry must finish startup — ready phase,
    // real threads, no banner — and touch no auth endpoint.
    const recoveryCalls = installInvoke({
      bridge_backend: "local",
      bridge_api: apiRoutes({ "GET /api/threads": { threads: [THREAD] } }),
    });
    assert.equal(await callHook(() => handle.hook.current.refreshThreads()), true);
    assert.equal(handle.hook.current.mode, "local");
    assert.equal(handle.hook.current.phase, "ready");
    assert.equal(handle.hook.current.threads.length, 1);
    assert.equal(handle.hook.current.failure, null);
    assert.deepEqual(recoveryCalls.map((call) => call.command), ["bridge_backend", "bridge_api"]);
    assert.equal(
      recoveryCalls.some(
        (call) => call.command === "bridge_sign_in" || call.command === "bridge_sign_out",
      ),
      false,
    );
    await unmount(handle);
  });
});

describe("useChat hosted sign-out receipts", () => {
  // Rust drops the Hosted local session and streams first, then attempts one
  // best-effort DELETE /api/auth/session. Its reply is the only evidence the
  // renderer ever gets, so only an exact, coherent receipt may be reported as
  // a normal sign-out. Anything else keeps the UI signed out and raises one of
  // two fixed warnings in the sign-in dialog.
  function hostedInvoke(overrides = {}) {
    return installInvoke({
      bridge_backend: "hosted",
      bridge_api: apiRoutes({ "GET /api/threads": { threads: [THREAD] } }),
      bridge_sign_in: { ok: true },
      ...overrides,
    });
  }

  async function readyHook(overrides) {
    const calls = hostedInvoke(overrides);
    const handle = await mountHook();
    await waitFor(() => handle.hook.current.phase === "ready", "hosted ready");
    return { calls, handle };
  }

  it("hosted: an unconfirmed revocation stays signed out with a warning that refresh does not dismiss", async () => {
    const { calls, handle } = await readyHook({
      bridge_api: apiRoutes({
        "GET /api/threads": { threads: [THREAD] },
        "GET /api/threads/t1": {
          ok: true,
          thread: THREAD,
          messages: [],
          last_seq: 0,
          has_more: false,
        },
      }),
      bridge_open_stream: () => undefined,
      bridge_close_stream: () => undefined,
      bridge_sign_out: { ok: true, revoked: 0, revocation: "unconfirmed" },
    });

    await callHook(() => handle.hook.current.openThread("t1"));
    await waitFor(() => handle.hook.current.activeId === "t1", "thread open");
    assert.equal(await callHook(() => handle.hook.current.injectComputerCard()), true);
    assert.equal(handle.hook.current.messages.length, 1);

    assert.equal(await callHook(() => handle.hook.current.signOut()), true);
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");
    // The local chat surface is gone even though the remote revocation is not
    // confirmed: thread, transcript, and synthetic cards were all dropped.
    assert.equal(handle.hook.current.activeId, null);
    assert.equal(handle.hook.current.messages.length, 0);
    assert.equal(handle.hook.current.threads.length, 0);
    assert.equal(handle.hook.current.failure, null);
    assert.equal(calls.filter((call) => call.command === "bridge_sign_out").length, 1);

    // A later background refresh (Retry, a stream-driven list reload, or the
    // 401 recovery path) is refused by the explicit-logout gate: it must not
    // dismiss the warning or repopulate the signed-out renderer.
    assert.equal(await callHook(() => handle.hook.current.refreshThreads()), false);
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");
    assert.equal(handle.hook.current.threads.length, 0);
    await unmount(handle);
  });

  it("hosted: a rejected sign-out reports an unverified outcome without echoing the error", async () => {
    const { handle } = await readyHook({
      bridge_sign_out: () => {
        // Rust's rejection may carry transport or server detail. The renderer
        // cannot promise local invalidation either, and must not repeat it.
        throw {
          status: 0,
          code: "hosted_sign_out_failed",
          message: "bearer redacted-but-internal-detail",
          retryable: true,
        };
      },
    });

    assert.equal(await callHook(() => handle.hook.current.signOut()), true);
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.signOutNotice, "sign_out_unverified");
    assert.equal(handle.hook.current.failure, null);
    assert.equal(
      JSON.stringify({
        failure: handle.hook.current.failure,
        notice: handle.hook.current.signOutNotice,
        messages: handle.hook.current.messages,
        threads: handle.hook.current.threads,
      }).includes("internal-detail"),
      false,
      "no rejected reply content reaches the renderer state",
    );
    await unmount(handle);
  });

  it("hosted: a missing or incoherent receipt is never treated as confirmed", async () => {
    const replies = [
      () => undefined, // the command answered nothing at all
      null,
      {},
      { ok: false, revoked: 0, revocation: "confirmed" },
      { ok: true, revoked: 2, revocation: "confirmed" },
      { ok: true, revoked: "1", revocation: "confirmed" },
      { ok: true, revoked: 1, revocation: "not_needed" },
      { ok: true, revoked: 1, revocation: "unconfirmed" },
      { ok: true, revoked: 0, revocation: "Confirmed" },
      { ok: true, revocation: "confirmed" },
    ];
    for (const reply of replies) {
      const label = typeof reply === "function" ? "undefined" : JSON.stringify(reply);
      const { handle } = await readyHook({ bridge_sign_out: reply });
      assert.equal(await callHook(() => handle.hook.current.signOut()), true, label);
      assert.equal(handle.hook.current.phase, "signed-out", label);
      assert.equal(handle.hook.current.signOutNotice, "sign_out_unverified", label);
      assert.equal(handle.hook.current.failure, null, label);
      await unmount(handle);
    }
  });

  it("hosted: confirmed and not_needed sign-outs stay quiet", async () => {
    const replies = [
      { ok: true, revoked: 1, revocation: "confirmed" },
      { ok: true, revoked: 0, revocation: "confirmed" },
      { ok: true, revoked: 0, revocation: "not_needed" },
    ];
    for (const reply of replies) {
      const label = JSON.stringify(reply);
      const { handle } = await readyHook({ bridge_sign_out: reply });
      assert.equal(await callHook(() => handle.hook.current.signOut()), true, label);
      assert.equal(handle.hook.current.phase, "signed-out", label);
      assert.equal(handle.hook.current.signOutNotice, null, label);
      assert.equal(handle.hook.current.failure, null, label);
      await unmount(handle);
    }
  });

  it("hosted: only an accepted sign-in retires the warning, and sign-in errors stay separate", async () => {
    let signInFails = true;
    const { handle } = await readyHook({
      bridge_sign_out: { ok: true, revoked: 0, revocation: "unconfirmed" },
      bridge_sign_in: () => {
        if (signInFails) {
          throw {
            status: 500,
            code: "server_error",
            message: "Sign-in is unavailable.",
            retryable: true,
          };
        }
        return { ok: true };
      },
    });

    assert.equal(await callHook(() => handle.hook.current.signOut()), true);
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");

    // A rejected sign-in leaves the prior sign-out warning in place: nothing
    // proved the old remote session was ever replaced. Its own failure stays
    // on the existing error channel.
    assert.equal(await callHook(() => handle.hook.current.signIn("owner-bearer")), false);
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");
    assert.equal(handle.hook.current.failure?.code, "server_error");
    assert.equal(handle.hook.current.failure?.message, "Sign-in is unavailable.");

    signInFails = false;
    assert.equal(await callHook(() => handle.hook.current.signIn("owner-bearer")), true);
    assert.equal(handle.hook.current.phase, "ready");
    assert.equal(handle.hook.current.signOutNotice, null);
    assert.equal(handle.hook.current.failure, null);
    await unmount(handle);
  });

  it("hosted: overlapping sign-outs share one call, and a later not_needed cannot erase unconfirmed", async () => {
    const gate = deferred();
    const replies = [gate.promise];
    const { calls, handle } = await readyHook({
      bridge_sign_out: () => replies.shift(),
    });

    let first;
    let second;
    await TestRenderer.act(async () => {
      first = handle.hook.current.signOut();
      second = handle.hook.current.signOut();
    });
    assert.equal(
      calls.filter((call) => call.command === "bridge_sign_out").length,
      1,
      "a pending sign-out is deduplicated into one IPC call",
    );

    gate.resolve({ ok: true, revoked: 0, revocation: "unconfirmed" });
    assert.deepEqual(await callHook(() => Promise.all([first, second])), [true, true]);
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");
    assert.equal(handle.hook.current.phase, "signed-out");

    // The next sign-out finds no committed session and answers not_needed. That
    // reports nothing about the earlier revocation, so the warning survives.
    replies.push({ ok: true, revoked: 0, revocation: "not_needed" });
    assert.equal(await callHook(() => handle.hook.current.signOut()), true);
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");
    await unmount(handle);
  });

  it("hosted: a pending logout refuses sign-in and joins one call; a new session starts only after the receipt", async () => {
    const gate = deferred();
    const { calls, handle } = await readyHook({
      bridge_api: apiRoutes({
        "GET /api/threads": { threads: [THREAD] },
        "GET /api/threads/t1": {
          ok: true,
          thread: THREAD,
          messages: [],
          last_seq: 0,
          has_more: false,
        },
      }),
      bridge_open_stream: () => undefined,
      bridge_close_stream: () => undefined,
      bridge_sign_out: () => gate.promise,
    });

    // A draft active session with no logout pending still reads and streams.
    await callHook(() => handle.hook.current.openThread("t1"));
    assert.equal(handle.hook.current.activeId, "t1");

    let pending;
    await TestRenderer.act(async () => {
      pending = handle.hook.current.signOut();
    });

    // Intent is immediate: signed-out shell, no thread, no stream, and no
    // warning until a receipt exists.
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.signOutPending, true);
    assert.equal(handle.hook.current.activeId, null);
    assert.equal(handle.hook.current.messages.length, 0);
    assert.equal(handle.hook.current.streamState, "closed");
    assert.equal(handle.hook.current.signOutNotice, null);

    // The dialog's sign-in action is inert while the receipt is open: no IPC,
    // no warning change, and the pasted bearer is left for the owner.
    assert.equal(await callHook(() => handle.hook.current.signIn("owner-bearer")), false);
    assert.equal(calls.some((call) => call.command === "bridge_sign_in"), false);

    // A second logout joins this attempt rather than reconciling another one.
    let overlapping;
    await TestRenderer.act(async () => {
      overlapping = handle.hook.current.signOut();
    });
    assert.equal(
      calls.filter((call) => call.command === "bridge_sign_out").length,
      1,
      "one revocation attempt per session",
    );

    // The explicit-logout gate refuses reads and actions while it is up.
    assert.equal(await callHook(() => handle.hook.current.refreshThreads()), false);
    await callHook(() => handle.hook.current.openThread("t1"));
    assert.equal(handle.hook.current.activeId, null);
    await callHook(() => handle.hook.current.decide("approval-1", "approve"));
    assert.equal(
      calls.some(
        (call) =>
          call.command === "bridge_api" && String(call.args?.path).startsWith("/api/approvals"),
      ),
      false,
    );

    gate.resolve({ ok: true, revoked: 0, revocation: "unconfirmed" });
    assert.deepEqual(await callHook(() => Promise.all([pending, overlapping])), [true, true]);
    assert.equal(handle.hook.current.signOutPending, false);
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");

    // The gate stays closed until a new accepted sign-in, which opens a fresh
    // session. Nothing here claims the old remote session is revoked.
    assert.equal(await callHook(() => handle.hook.current.refreshThreads()), false);
    assert.equal(await callHook(() => handle.hook.current.signIn("owner-bearer")), true);
    assert.equal(handle.hook.current.phase, "ready");
    assert.equal(handle.hook.current.signOutNotice, null);
    assert.equal(await callHook(() => handle.hook.current.refreshThreads()), true);
    assert.equal(handle.hook.current.threads.length, 1);
    const streamsBefore = calls.filter((call) => call.command === "bridge_open_stream").length;
    await callHook(() => handle.hook.current.openThread("t1"));
    assert.equal(handle.hook.current.activeId, "t1");
    assert.equal(
      calls.filter((call) => call.command === "bridge_open_stream").length,
      streamsBefore + 1,
      "the new accepted session may open its own stream",
    );

    // A logout on this new session is its own revocation attempt, never a join
    // of the previous session's settled promise.
    assert.equal(await callHook(() => handle.hook.current.signOut()), true);
    assert.equal(
      calls.filter((call) => call.command === "bridge_sign_out").length,
      2,
      "the old revocation promise is not reused for the new session",
    );
    await unmount(handle);
  });

  it("hosted: a sign-in issued before a newer logout cannot clear the warning or reopen the UI", async () => {
    const signInGate = deferred();
    const { calls, handle } = await readyHook({
      bridge_sign_in: () => signInGate.promise,
      bridge_sign_out: { ok: true, revoked: 0, revocation: "unconfirmed" },
    });

    let issued;
    await TestRenderer.act(async () => {
      issued = handle.hook.current.signIn("owner-bearer");
    });

    // The logout is stamped later, so it is the newer explicit action and wins
    // immediately: signed out, warning available from its receipt.
    assert.equal(await callHook(() => handle.hook.current.signOut()), true);
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");
    const signIns = calls.filter((call) => call.command === "bridge_sign_in").length;
    const apiCalls = calls.filter((call) => call.command === "bridge_api").length;

    // The older sign-in IPC resolves successfully afterwards and is discarded:
    // it must not clear the warning, start a session, or replay anything.
    signInGate.resolve({ ok: true });
    assert.equal(await callHook(() => issued), false);
    await flush();
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");
    assert.equal(handle.hook.current.failure, null);
    assert.equal(calls.filter((call) => call.command === "bridge_sign_in").length, signIns);
    assert.equal(calls.filter((call) => call.command === "bridge_api").length, apiCalls);
    await unmount(handle);
  });

  it("hosted: a superseded sign-in failure cannot replace the logout's fixed warning", async () => {
    const signInGate = deferred();
    const { handle } = await readyHook({
      bridge_sign_in: () => signInGate.promise,
      bridge_sign_out: { ok: true, revoked: 0, revocation: "unconfirmed" },
    });

    let issued;
    await TestRenderer.act(async () => {
      issued = handle.hook.current.signIn("owner-bearer");
    });
    assert.equal(await callHook(() => handle.hook.current.signOut()), true);

    signInGate.reject({
      status: 500,
      code: "server_error",
      message: "Sign-in is unavailable.",
      retryable: true,
    });
    assert.equal(await callHook(() => issued), false);
    await flush();
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");
    assert.equal(handle.hook.current.failure, null, "a stale failure never reaches the dialog");
    await unmount(handle);
  });

  it("hosted: a list read issued before logout cannot repopulate the signed-out renderer", async () => {
    const readGate = deferred();
    let served = 0;
    const { handle } = await readyHook({
      bridge_api: () => {
        served += 1;
        if (served === 1) return { threads: [THREAD] };
        return readGate.promise;
      },
      bridge_sign_out: { ok: true, revoked: 0, revocation: "confirmed" },
    });

    let refresh;
    await TestRenderer.act(async () => {
      refresh = handle.hook.current.refreshThreads();
    });
    assert.equal(await callHook(() => handle.hook.current.signOut()), true);
    assert.equal(handle.hook.current.threads.length, 0);

    readGate.resolve({
      threads: [THREAD, { id: "t2", title: "Two", updated_at: new Date().toISOString() }],
    });
    assert.equal(await callHook(() => refresh), false);
    assert.equal(handle.hook.current.threads.length, 0);
    assert.equal(handle.hook.current.phase, "signed-out");
    await unmount(handle);
  });

  it("hosted: a snapshot issued before logout cannot show a message or open a stream", async () => {
    const snapshotGate = deferred();
    const { calls, handle } = await readyHook({
      bridge_api: (args) => {
        const key = `${args.method} ${String(args.path).split("?")[0]}`;
        if (key === "GET /api/threads") return { threads: [THREAD] };
        if (key === "GET /api/threads/t1") return snapshotGate.promise;
        throw { status: 404, code: "not_found", message: `no stub for ${key}`, retryable: false };
      },
      bridge_open_stream: () => undefined,
      bridge_close_stream: () => undefined,
      bridge_sign_out: { ok: true, revoked: 0, revocation: "confirmed" },
    });

    let opening;
    await TestRenderer.act(async () => {
      opening = handle.hook.current.openThread("t1");
    });
    assert.equal(await callHook(() => handle.hook.current.signOut()), true);

    snapshotGate.resolve({
      ok: true,
      thread: THREAD,
      messages: [
        { id: "m1", role: "assistant", blocks: [{ type: "text", text: "old session" }] },
      ],
      last_seq: 1,
      has_more: false,
    });
    await callHook(() => opening);
    assert.equal(calls.some((call) => call.command === "bridge_open_stream"), false);
    assert.equal(handle.hook.current.messages.length, 0);
    assert.equal(handle.hook.current.activeId, null);
    assert.equal(handle.hook.current.streamState, "closed");
    await unmount(handle);
  });

  it("hosted: a chat action that fails after logout cannot replace the fixed warning", async () => {
    const sendGate = deferred();
    const { handle, calls } = await readyHook({
      bridge_api: (args) => {
        const key = `${args.method} ${String(args.path).split("?")[0]}`;
        if (key === "GET /api/threads") return { threads: [THREAD] };
        if (key === "GET /api/threads/t1") {
          return { ok: true, thread: THREAD, messages: [], last_seq: 0, has_more: false };
        }
        if (key === "POST /api/threads/t1/turns") return sendGate.promise;
        throw { status: 404, code: "not_found", message: `no stub for ${key}`, retryable: false };
      },
      bridge_open_stream: () => undefined,
      bridge_close_stream: () => undefined,
      bridge_sign_out: { ok: true, revoked: 0, revocation: "unconfirmed" },
    });

    const target = await callHook(() => handle.hook.current.openThread("t1"));
    assert.ok(target, "the original session obtained a ready target");
    let sending;
    await TestRenderer.act(async () => {
      sending = handle.hook.current.send(target, "hello");
    });
    assert.equal(calls.filter(({ command, args }) =>
      command === "bridge_api" && args.method === "POST" && args.path === "/api/threads/t1/turns"
    ).length, 1, "the stale failure is from a POST actually started before sign-out");
    assert.equal(await callHook(() => handle.hook.current.signOut()), true);

    sendGate.reject({
      status: 500,
      code: "server_error",
      message: "The turn did not start.",
      retryable: true,
    });
    assert.equal(await callHook(() => sending), "failed");
    await flush();
    // A failure from the old session must not close the sign-in dialog or
    // displace the receipt's fixed warning.
    assert.equal(handle.hook.current.phase, "signed-out");
    assert.equal(handle.hook.current.signOutNotice, "revocation_unconfirmed");
    assert.equal(handle.hook.current.failure, null);
    await unmount(handle);
  });

  it("hosted: delayed chat events cannot refresh or reopen the signed-out renderer", async () => {
    const events = [];
    globalThis.__KELP_LISTEN__ = (name, handler) => events.push({ name, handler });
    try {
      const calls = installInvoke({
        bridge_backend: "hosted",
        bridge_api: apiRoutes({ "GET /api/threads": { threads: [THREAD] } }),
        bridge_sign_out: { ok: true, revoked: 0, revocation: "confirmed" },
      });
      const handle = await mountHook();
      await waitFor(() => handle.hook.current.phase === "ready", "hosted ready");
      await waitFor(
        () => events.some((entry) => entry.name === "chat-event"),
        "event subscription",
      );

      assert.equal(await callHook(() => handle.hook.current.signOut()), true);
      const callsAfterLogout = calls.length;

      // A frame queued by the old stream must not re-open the list or the
      // stream state while the old Rust cookies may still be valid.
      const chatEvent = events.find((entry) => entry.name === "chat-event");
      const streamState = events.find((entry) => entry.name === "chat-stream-state");
      await TestRenderer.act(async () => {
        chatEvent.handler({
          payload: { threadId: "t1", id: "7", event: "thread_updated", data: {} },
        });
        streamState.handler({ payload: { threadId: "t1", state: "open" } });
      });
      await flush();

      assert.equal(calls.length, callsAfterLogout, "no IPC from delayed events");
      assert.equal(handle.hook.current.threads.length, 0);
      assert.equal(handle.hook.current.streamState, "closed");
      assert.equal(handle.hook.current.phase, "signed-out");
      assert.equal(handle.hook.current.messages.length, 0);
      await unmount(handle);
    } finally {
      delete globalThis.__KELP_LISTEN__;
    }
  });
});

describe("App mounts the hosted-only surfaces behind the mode", () => {
  const root = new URL("..", import.meta.url);
  const read = (rel) => readFileSync(new URL(rel, root), "utf8");

  it("enables the viewer only for a confirmed hosted mode", () => {
    const app = read("src/App.tsx");
    assert.match(app, /useViewer\(\{ enabled: chat\.phase === "ready" && hosted \}\)/);
    assert.match(app, /const hosted = chat\.mode === "hosted";/);
  });

  it("mounts the sign-in dialog, Sign out, and the Sign in action only when hosted", () => {
    const app = read("src/App.tsx");
    assert.match(app, /\{hosted && \(\s*<Dialog/);
    assert.match(app, /\{hosted && \(\s*<Box sx=\{\{ p: 1\.5 \}\}>/);
    assert.match(app, /\{hosted && \(\s*<Button color="inherit" size="small" onClick=\{\(\) => setAskSignIn\(true\)\}/);
  });

  it("shows the fixed sign-out warning in the hosted sign-in dialog, apart from sign-in errors", () => {
    const app = read("src/App.tsx");
    const start = app.indexOf("{chat.signOutNotice && (");
    assert.notEqual(start, -1, "the dialog renders the sign-out notice");
    const block = app.slice(start, app.indexOf("</Alert>", start));
    assert.match(block, /severity="warning"/);
    // Fixed renderer copy keyed by the hook's notice code: no bridge message,
    // error string, or response body is interpolated into the warning.
    assert.match(block, /\{SIGN_OUT_NOTICE\[chat\.signOutNotice\]\}/);
    assert.doesNotMatch(block, /failure/, "the warning never renders bridge errors");
    assert.match(app, /const SIGN_OUT_NOTICE: Record<SignOutNoticeCode, string> = \{/);
    assert.ok(app.includes("Kelp could not confirm the remote session was revoked."));
    assert.ok(app.includes("Kelp could not confirm this sign-out completed."));
    // A later sign-in starts a new session; it never claims to revoke the old
    // remote one, and the copy says so.
    assert.ok(app.includes("signing in again does not revoke it."));

    // It lives inside the dialog content, and the sign-in failure keeps its
    // own, separate error alert.
    const dialog = app.slice(app.indexOf("<DialogContent>"), app.indexOf("</DialogContent>"));
    assert.ok(dialog.includes("{chat.signOutNotice && ("), "warning is in the sign-in dialog");
    assert.match(app, /<Alert severity="error" sx=\{\{ mt: 2 \}\}>/);
  });

  it("keeps the pasted bearer while a sign-out receipt is outstanding", () => {
    const app = read("src/App.tsx");
    assert.match(app, /const signInBlocked = chat\.signOutPending \|\| !bearer\.trim\(\);/);
    // Both submit paths survive (see bearer_persistence), and each refuses
    // before clearing the field: a refused submit leaves the paste intact.
    assert.equal((app.match(/setBearer\(""\);/g) ?? []).length, 2);
    assert.match(
      app,
      /if \(event\.key === "Enter" && !signInBlocked\) \{\s*setAskSignIn\(false\);\s*void chat\.signIn\(bearer\.trim\(\)\);\s*setBearer\(""\);/,
    );
    assert.match(
      app,
      /onClick=\{\(\) => \{\s*if \(signInBlocked\) return;\s*setAskSignIn\(false\);\s*void chat\.signIn\(bearer\.trim\(\)\);\s*setBearer\(""\);/,
    );
    assert.match(app, /disabled=\{signInBlocked\}/);
    assert.match(app, /Waiting for the previous sign-out to finish\./);
  });

  it("mounts neither the Computer tab nor the viewport pane outside hosted", () => {
    const app = read("src/App.tsx");
    assert.match(app, /\{hosted && \(\s*<Tab\s+value="computer"/);
    assert.match(app, /\{hosted && \(\s*<Box\s+inert=\{!computerOpen\}/);
    assert.match(app, /label="Local \(developer\)"/);
  });

  it("gates debug card event injection to hosted, and passes no viewer host in Local", () => {
    const app = read("src/App.tsx");
    assert.match(app, /if \(chat\.mode !== "hosted"\) return;/);
    assert.match(app, /if \(current\.mode !== "hosted"\) return;/);
    // The viewer host is only built when hosted, so a Local transcript card
    // has nothing to connect with.
    assert.match(app, /hosted\s*\?\s*\{\s*viewer:/);
  });

  it("never exposes a Local URL or port through the UI", () => {
    const app = read("src/App.tsx");
    const bridge = read("src/bridge.ts");
    assert.doesNotMatch(app, /serverUrl|127\.0\.0\.1|localhost/);
    assert.doesNotMatch(bridge, /127\.0\.0\.1|localhost/);
    assert.match(bridge, /backendMode: \(\) => call<unknown>\("bridge_backend"\)/);
  });
});

describe("New chat exposes an exact accessible name", () => {
  const root = new URL("..", import.meta.url);
  const read = (rel) => readFileSync(new URL(rel, root), "utf8");

  it("labels the primary New chat Button, not any other control", () => {
    const app = read("src/App.tsx");
    // Collect complete JSX blocks for actual MUI <Button> elements (not
    // IconButton) so an attribute added to some unrelated control cannot
    // satisfy this contract. The primary New chat control is the single
    // Button that both invokes chat.newChat() and renders the visible copy.
    const buttons = [];
    let cursor = 0;
    for (;;) {
      const start = app.indexOf("<Button", cursor);
      if (start === -1) break;
      const close = app.indexOf("</Button>", start);
      assert.notEqual(close, -1, "every <Button> closes");
      buttons.push(app.slice(start, close + "</Button>".length));
      cursor = close + "</Button>".length;
    }
    const newChat = buttons.filter(
      (block) => block.includes("chat.newChat()") && />\s*New chat\s*</.test(block),
    );
    assert.equal(newChat.length, 1, "one Button owns the handler and the visible copy");

    const [block] = newChat;
    assert.match(
      block,
      /aria-label="New chat"/,
      "the primary New chat Button has an explicit accessible name",
    );
    // The accessible name, visible copy, add icon, click handler, and
    // readiness/auth gates all belong to the same control.
    assert.match(block, /startIcon=\{<AddRoundedIcon \/>\}/);
    assert.match(block, /onClick=\{\(\) => void chat\.newChat\(\)\}/);
    assert.match(block, /disabled=\{chat\.phase !== "ready" \|\| chat\.actionsBlocked\}/);
    assert.match(block, />\s*New chat\s*</);
  });
});

describe("Sidebar thread rows do not duplicate the New chat landmark", () => {
  const root = new URL("..", import.meta.url);
  const read = (rel) => readFileSync(new URL(rel, root), "utf8");

  // The sealed `journey_ready_composer/landmark_ambiguous` diagnostic proves
  // more than one eligible exact "New chat" landmark exists. The primary
  // Button above already owns that exact accessible name, so a persisted
  // thread literally titled "New chat" must not add a second one. Only that
  // exact title gets a distinct "Open New chat" name; ordinary rows keep the
  // thread title as their accessible name (the later `_chat_journey`
  // first-prompt history reopen locates rows by that exact title text).
  it("overrides only the exact New chat title on the mapped thread row", () => {
    const app = read("src/App.tsx");

    // Isolate the actual row inside group.threads.map, not the primary
    // Button or any unrelated control.
    const mapStart = app.indexOf("group.threads.map((thread) => (");
    assert.notEqual(mapStart, -1, "the sidebar maps group.threads");
    const start = app.indexOf("<ListItemButton", mapStart);
    assert.notEqual(start, -1, "the mapped row is a ListItemButton");
    const close = app.indexOf("</ListItemButton>", start);
    assert.notEqual(close, -1, "the mapped row closes");
    const row = app.slice(start, close + "</ListItemButton>".length);

    // The visible title, selection, and open handler stay on the same row.
    assert.match(row, /key=\{thread\.id\}/);
    assert.match(row, /selected=\{thread\.id === chat\.activeId\}/);
    assert.match(row, /onClick=\{\(\) => void chat\.openThread\(thread\.id\)\}/);
    assert.match(row, /primary=\{thread\.title \|\| "Untitled"\}/);

    // Exactly one aria-label, and it is the exact-title conditional:
    // "Open New chat" only for title === "New chat"; every other title keeps
    // its natural accessible name via undefined (no blanket prefix).
    assert.equal(
      row.split("aria-label").length - 1,
      1,
      "the row has exactly one aria-label",
    );
    assert.match(
      row,
      /aria-label=\{thread\.title === "New chat" \? "Open New chat" : undefined\}/,
      "only the exact New chat title gets the disambiguated name",
    );
    assert.doesNotMatch(row, /aria-label="New chat"/);
    assert.doesNotMatch(row, /"Open "|\+\s*thread\.title|`Open \$\{/);
  });
});

describe("Overlay and transcript keep hosted auth/approval actions behind the mode", () => {
  const root = new URL("..", import.meta.url);
  const read = (rel) => readFileSync(new URL(rel, root), "utf8");
  const count = (text, needle) => text.split(needle).length - 1;

  it("OverlayPanel: placeholder asks for sign-in only when hosted and signed out", () => {
    const overlay = read("src/OverlayPanel.tsx");
    assert.match(overlay, /const hosted = chat\.mode === "hosted";/);
    assert.match(overlay, /const signInRequired = hosted && chat\.phase === "signed-out";/);
    // Exactly one sign-in literal, in the placeholder's sign-in branch. Local
    // and unconfirmed modes must not be described as signed out.
    assert.equal(count(overlay, '"Sign in from the full app"'), 1);
    assert.match(overlay, /placeholder=\{placeholder\}/);
    assert.match(
      overlay,
      /const placeholder = ready\s*\?\s*"Ask Kelp…"\s*:\s*signInRequired\s*\?\s*"Sign in from the full app"\s*:\s*chat\.phase === "loading"\s*\?\s*"Connecting…"\s*:\s*"Kelp is unavailable";/,
    );
  });

  it("OverlayPanel: expanded fallback is neutral outside hosted signed-out", () => {
    const overlay = read("src/OverlayPanel.tsx");
    assert.equal(count(overlay, '"Sign in from the full app to chat here."'), 1);
    // The old unconditional fallback made every not-ready phase look like a
    // missing credential.
    assert.doesNotMatch(
      overlay,
      /chat\.failure\?\.message \?\? "Sign in from the full app to chat here\."/,
    );
    assert.match(
      overlay,
      /signInRequired\s*\?\s*"Sign in from the full app to chat here\."\s*:\s*chat\.failure\?\.message \?\? "Kelp is unavailable right now\."/,
    );
  });

  it("OverlayPanel: approval decisions are only wired on hosted", () => {
    const overlay = read("src/OverlayPanel.tsx");
    assert.match(overlay, /const decide = hosted && !chat\.actionsBlocked && !chat\.lifecyclePending \? chat\.decide : undefined;/);
    assert.match(overlay, /onDecide=\{decide\}/);
    assert.match(
      overlay,
      /onDecide\?: \(id: string, decision: "approve" \| "deny"\) => void;/,
    );
  });

  it("App: the transcript receives no decision handler outside hosted", () => {
    const app = read("src/App.tsx");
    assert.match(app, /onDecide=\{hosted && !chat\.actionsBlocked && !chat\.lifecyclePending \? chat\.decide : undefined\}/);
    assert.match(
      app,
      /onDecide\?: \(id: string, decision: "approve" \| "deny"\) => void;/,
    );
  });

  it("Blocks: approval buttons render only when a decision handler exists", () => {
    const blocks = read("src/Blocks.tsx");
    assert.match(blocks, /\{pending && onDecide \? \(/);
    // The read-only status caption remains the fallback for every other state,
    // including a stale pending card in a Local transcript.
    assert.match(blocks, /statusLabel\(APPROVAL_STATUS, approval\.status\)/);
    assert.match(blocks, /Object\.hasOwn\(labels, status\) \? labels\[status\] : status/);
    assert.doesNotMatch(blocks, /onDecide\?\.\(/, "no no-op buttons behind an optional call");
  });
});

describe("main window close semantics", () => {
  const root = new URL("..", import.meta.url);
  const read = (rel) => readFileSync(new URL(rel, root), "utf8");

  // Slice a top-level Rust fn body so a policy assertion cannot accidentally
  // match a call site or another handler with the same event.
  function fnBody(source, name) {
    const start = source.indexOf(`fn ${name}`);
    assert.notEqual(start, -1, `missing fn ${name}`);
    const open = source.indexOf("{", start);
    let depth = 0;
    for (let i = open; i < source.length; i++) {
      if (source[i] === "{") depth += 1;
      else if (source[i] === "}" && (depth -= 1) === 0) {
        return source.slice(open, i + 1);
      }
    }
    throw new Error(`unterminated fn ${name}`);
  }

  it("hosted close only hides the main window", () => {
    const main = read("src-tauri/src/main.rs");
    const hosted = fnBody(main, "keep_main_alive");
    assert.match(hosted, /WindowEvent::CloseRequested/);
    assert.match(hosted, /api\.prevent_close\(\)/);
    assert.match(hosted, /window\.hide\(\)/);
    assert.doesNotMatch(hosted, /\.exit\(/, "hosted must never exit on window close");
  });

  it("local close requests the orderly app exit handled by RunEvent::Exit", () => {
    const main = read("src-tauri/src/main.rs");
    const local = fnBody(main, "close_local_on_main_exit");
    assert.match(local, /WindowEvent::CloseRequested/);
    assert.match(local, /\.exit\(0\)/);
    // The handler only requests exit: the closed flag, stream drain, and child
    // reap stay in the single central RunEvent::Exit teardown.
    assert.doesNotMatch(local, /prevent_close|\.hide\(|shutdown|cancel_all_streams/);
    assert.equal(
      main.split(".exit(0)").length - 1,
      1,
      "only the Local main-close handler requests an app exit",
    );
  });

  it("each backend installs its own main-close policy through the shared effects", () => {
    const main = read("src-tauri/src/main.rs");
    const setup = read("src-tauri/src/setup_desktop.rs");
    const effects = fnBody(main, "install_window_effects");
    assert.match(effects, /DesktopBackend::Hosted\s*=>\s*keep_main_alive\(app\)/);
    assert.match(effects, /DesktopBackend::Local\s*=>\s*close_local_on_main_exit\(app\)/);
    assert.match(main, /install_window_effects\(app\.handle\(\), DesktopBackend::Hosted\)/);
    assert.match(main, /install_window_effects\(app\.handle\(\), DesktopBackend::Local\)/);

    // Teardown was extracted into one helper, but both RunEvent::Exit handlers
    // must still reach it: the legacy Local path and the bundled setup shell.
    const local = fnBody(main, "run_local");
    assert.match(local, /RunEvent::Exit/, "legacy Local must handle RunEvent::Exit");
    assert.match(local, /drain_local\(handle\)/, "legacy Local must call drain_local");
    assert.doesNotMatch(
      local,
      /runtime\.shutdown\(\)/,
      "Local teardown must stay centralized in drain_local",
    );

    assert.match(setup, /RunEvent::Exit/, "bundled shell must handle RunEvent::Exit");
    assert.match(setup, /drain_local\(handle\)/, "bundled shell must call drain_local");

    // The shared helper preserves the original order: set the closed flag,
    // cancel/drain stream registrations, then close and reap the owned child.
    const drain = fnBody(main, "drain_local");
    const markClosed = drain.indexOf("mark_closed()");
    const cancelAll = drain.indexOf("cancel_all_streams()");
    const shutdown = drain.indexOf("shutdown()");
    assert.notEqual(markClosed, -1, "drain_local must mark the child closed");
    assert.notEqual(cancelAll, -1, "drain_local must cancel stream registrations");
    assert.notEqual(shutdown, -1, "drain_local must close and reap the child");
    assert.ok(
      markClosed < cancelAll && cancelAll < shutdown,
      "drain_local order must be mark_closed -> cancel_all_streams -> shutdown",
    );
    assert.doesNotMatch(drain, /\.exit\(/, "exit stays with the event handlers");
  });
});
