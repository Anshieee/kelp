// Behavior suite for the isolated Linux setup window (`src/Setup.tsx`).
//
// The window is the only webview surface that owns first-run choice and
// startup recovery. Its whole wire contract is five no-argument commands —
// `setup_status`, `setup_choose_local`, `setup_retry`, `setup_use_hosted`,
// `setup_quit` — and eight status strings. Nothing here may reach the chat
// bridge, and every failure path has to stay status-only: no paths, keys,
// URLs, or raw rejections in the UI.
//
// `node --test` cannot parse TSX, so this file registers an in-process module
// hook that transpiles `.tsx` with the esbuild already in `node_modules`
// (Vite's own dependency). The component under test is unmodified: the fake
// `invoke` prop is the same seam the Tauri entry uses, not a test-only fork.
//
// A running app never mounts this component with a synchronous status: the
// first check is deferred in the tests to prove the neutral loading state, and
// the in-flight promises prove the duplicate-action guard. Polling uses real
// (very short) timers because the bound is a wall-clock interval in the real
// window; assertions only count invocations, not elapsed time.

import { registerHooks } from "node:module";
import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { afterEach, before, describe, it } from "node:test";
import assert from "node:assert/strict";

// React 19 strips `act` from the production bundle, and CI shells often export
// NODE_ENV=production. Pin it before any react import below.
process.env.NODE_ENV = "test";

if (typeof registerHooks !== "function") {
  throw new Error(
    "these tests need module.registerHooks (Node >= 22.15) to load Setup.tsx",
  );
}

const esbuild = await import("esbuild");

registerHooks({
  // The repo's TS style omits extensions; Node does not guess them. Mirror the
  // existing helper's rule for relative imports out of the component.
  resolve(specifier, context, nextResolve) {
    if (
      (specifier.startsWith("./") || specifier.startsWith("../")) &&
      typeof context.parentURL === "string" &&
      /\.tsx?$/.test(context.parentURL) &&
      !/\.[a-zA-Z]+$/.test(specifier)
    ) {
      for (const extension of [".ts", ".tsx"]) {
        const candidate = new URL(specifier + extension, context.parentURL);
        if (existsSync(fileURLToPath(candidate))) {
          return { url: candidate.href, shortCircuit: true };
        }
      }
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (!url.startsWith("file:") || !url.endsWith(".tsx")) {
      return nextLoad(url, context);
    }
    const filename = fileURLToPath(url);
    const { code } = esbuild.transformSync(readFileSync(filename, "utf8"), {
      loader: "tsx",
      format: "esm",
      jsx: "automatic",
      target: "node22",
      sourcefile: filename,
    });
    return { format: "module", source: code, shortCircuit: true };
  },
});

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const root = new URL("..", import.meta.url);
const read = (rel) => readFileSync(new URL(rel, root), "utf8");

// Every mounted renderer is unmounted after its test, so a `starting` poll
// timer can never outlive the case that created it (a leaked timer would both
// warn about updates outside `act` and keep the runner alive).
const mounted = [];

const STATUSES = [
  "choose",
  "starting",
  "runtime_invalid",
  "state_invalid",
  "setup_busy",
  "model_access_unavailable",
  "start_failed",
  "save_failed",
];

const COMMANDS = [
  "setup_status",
  "setup_choose_local",
  "setup_retry",
  "setup_use_hosted",
  "setup_quit",
];

let React;
let TestRenderer;
let act;
let Setup;
let parseSetupStatus;
let actionsFor;
let SETUP_STATUSES;

before(async () => {
  React = await import("react");
  TestRenderer = await import("react-test-renderer");
  ({ act } = TestRenderer);
  ({
    default: Setup,
    parseSetupStatus,
    actionsFor,
    SETUP_STATUSES,
  } = await import("../src/Setup.tsx"));
});

afterEach(async () => {
  for (const renderer of mounted.splice(0)) {
    await act(async () => {
      renderer.unmount();
    });
  }
});

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/** Record every command + argument shape while answering from `handler`. */
function makeInvoke(handler) {
  const calls = [];
  const invoke = async (command, args) => {
    calls.push({ command, args });
    return handler(command, args, calls);
  };
  return { invoke, calls };
}

const flush = () =>
  act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });

async function mount(props) {
  let renderer;
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(Setup, props));
  });
  mounted.push(renderer);
  return renderer;
}

async function mountStatus(status, extra = {}) {
  const { invoke, calls } = makeInvoke(() => status);
  const renderer = await mount({ invoke, ...extra });
  await flush();
  return { renderer, calls };
}

function textOf(instance) {
  const parts = [];
  const walk = (node) => {
    if (typeof node === "string") {
      parts.push(node);
      return;
    }
    if (typeof node === "number") {
      parts.push(String(node));
      return;
    }
    if (Array.isArray(node)) {
      node.forEach(walk);
      return;
    }
    if (node && node.children) walk(node.children);
  };
  walk(instance.children ?? []);
  return parts.join("").replace(/\s+/g, " ").trim();
}

function renderedText(renderer) {
  const parts = [];
  const walk = (node) => {
    if (node == null) return;
    if (typeof node === "string" || typeof node === "number") {
      parts.push(String(node));
      return;
    }
    if (Array.isArray(node)) {
      node.forEach(walk);
      return;
    }
    walk(node.children);
  };
  walk(renderer.toJSON());
  return parts.join(" ").replace(/\s+/g, " ").trim();
}

function buttonList(renderer) {
  return renderer.root.findAll((node) => node.type === "button");
}

function labels(renderer) {
  return buttonList(renderer).map(textOf);
}

function buttonByLabel(renderer, label) {
  const matches = buttonList(renderer).filter((node) => textOf(node) === label);
  assert.equal(matches.length, 1, `expected exactly one "${label}" button`);
  return matches[0];
}

function liveRegion(renderer) {
  const matches = renderer.root.findAll(
    (node) =>
      node.props && (node.props.role === "status" || node.props.role === "alert"),
  );
  assert.equal(matches.length, 1, "expected exactly one live region");
  return matches[0];
}

function setupState(renderer) {
  const matches = renderer.root.findAll(
    (node) => node.props && node.props["data-setup-state"] !== undefined,
  );
  assert.equal(matches.length, 1, "expected one setup state marker");
  return matches[0].props["data-setup-state"];
}

async function press(renderer, label) {
  const button = buttonByLabel(renderer, label);
  await act(async () => {
    button.props.onClick();
  });
  await flush();
  return button;
}

async function waitFor(predicate, message, timeoutMs = 2000) {
  const start = Date.now();
  while (!predicate()) {
    if (Date.now() - start > timeoutMs) throw new Error(`timed out: ${message}`);
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 5));
    });
  }
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// ---------------------------------------------------------------------------
// Wire contract
// ---------------------------------------------------------------------------

describe("status parsing", () => {
  it("accepts exactly the eight frozen status strings, in contract order", () => {
    assert.deepEqual([...SETUP_STATUSES], STATUSES);
    for (const status of STATUSES) {
      assert.equal(parseSetupStatus(status), status);
    }
  });

  it("fails closed for anything that is not one of them", () => {
    for (const value of [
      undefined,
      null,
      0,
      42,
      true,
      "",
      "choose ",
      "CHOOSE",
      "hosted",
      "ok",
      "success",
      { status: "choose" },
      ["choose"],
    ]) {
      assert.equal(parseSetupStatus(value), null, `unexpected ${JSON.stringify(value)}`);
    }
  });
});

// ---------------------------------------------------------------------------
// Initial check
// ---------------------------------------------------------------------------

describe("initial check", () => {
  it("invokes setup_status on load with no arguments and starts neutral", async () => {
    const gate = deferred();
    const { invoke, calls } = makeInvoke(() => gate.promise);
    const renderer = await mount({ invoke });

    assert.deepEqual(calls, [{ command: "setup_status", args: undefined }]);
    assert.equal(setupState(renderer), "loading");
    const live = liveRegion(renderer);
    assert.equal(live.props.role, "status");
    assert.equal(live.props["aria-live"], "polite");
    assert.match(textOf(live), /checking this computer's setup/i);
    assert.deepEqual(labels(renderer), ["Quit"]);

    await act(async () => {
      gate.resolve("choose");
    });
    await flush();
    assert.equal(setupState(renderer), "choose");
  });

  it("fails closed on a transport error without echoing the rejection", async () => {
    const { invoke, calls } = makeInvoke(() => {
      throw {
        code: "ipc_failed",
        message: "command setup_status failed at /home/ansh/.local/kelp/state.json",
        retryable: true,
      };
    });
    const renderer = await mount({ invoke });
    await flush();

    assert.equal(calls.length, 1);
    assert.equal(setupState(renderer), "unverified");
    const live = liveRegion(renderer);
    assert.equal(live.props.role, "alert");
    assert.equal(live.props["aria-live"], "assertive");

    const text = renderedText(renderer);
    assert.match(text, /could not/i);
    assert.doesNotMatch(text, /ipc_failed|state\.json|\/home\/|failed at/i);
    assert.deepEqual(labels(renderer), ["Retry", "Quit"]);
    assert.ok(!labels(renderer).some((label) => /hosted/i.test(label)));
  });

  it("fails closed on an unrecognized status payload", async () => {
    const { invoke } = makeInvoke(() => ({ ok: true, status: "choose" }));
    const renderer = await mount({ invoke });
    await flush();

    assert.equal(setupState(renderer), "unverified");
    assert.equal(liveRegion(renderer).props.role, "alert");
    assert.deepEqual(labels(renderer), ["Retry", "Quit"]);
  });

  it("fails closed when setup_status resolves nothing", async () => {
    for (const empty of [undefined, null]) {
      const { invoke } = makeInvoke(() => empty);
      const renderer = await mount({ invoke });
      await flush();
      assert.equal(setupState(renderer), "unverified");
      assert.ok(!labels(renderer).some((label) => /hosted/i.test(label)));
      await act(async () => renderer.unmount());
    }
  });
});

// ---------------------------------------------------------------------------
// First-run choice
// ---------------------------------------------------------------------------

describe("first-run choice", () => {
  it("offers a clearly separated Local, Hosted-for-this-launch, and Quit", async () => {
    const { renderer, calls } = await mountStatus("choose");

    assert.equal(calls.length, 1);
    assert.deepEqual(labels(renderer), [
      "Set up Local",
      "Continue with Hosted",
      "Quit",
    ]);
    const text = renderedText(renderer);
    assert.match(text, /run kelp locally/i);
    assert.match(text, /does not save/i);
    // The hosted button points at the caveat rather than relying on proximity.
    const hosted = buttonByLabel(renderer, "Continue with Hosted");
    assert.equal(hosted.props.type, "button");
    assert.ok(
      hosted.props["aria-describedby"] &&
        renderer.root.findAll(
          (node) =>
            node.props && node.props.id === hosted.props["aria-describedby"],
        ).length === 1,
    );
  });

  it("dispatches each first-run action as its frozen no-argument command", async () => {
    for (const [label, command] of [
      ["Set up Local", "setup_choose_local"],
      ["Continue with Hosted", "setup_use_hosted"],
      ["Quit", "setup_quit"],
    ]) {
      const { invoke, calls } = makeInvoke(() => "choose");
      const renderer = await mount({ invoke });
      await flush();
      await press(renderer, label);

      assert.deepEqual(
        calls.map((call) => call.command),
        ["setup_status", command],
      );
      assert.ok(calls.every((call) => call.args === undefined));
      await act(async () => renderer.unmount());
    }
  });

  it("renders a status returned by an action instead of assuming success", async () => {
    const { invoke } = makeInvoke((command) =>
      command === "setup_use_hosted" ? "save_failed" : "choose",
    );
    const renderer = await mount({ invoke });
    await flush();
    await press(renderer, "Continue with Hosted");

    assert.equal(setupState(renderer), "save_failed");
    assert.ok(labels(renderer).includes("Use Hosted for this launch"));
  });

  it("keeps the last view when an action resolves as the window closes", async () => {
    const { invoke, calls } = makeInvoke((command) =>
      command === "setup_choose_local" ? undefined : "choose",
    );
    const renderer = await mount({ invoke });
    await flush();
    await press(renderer, "Set up Local");

    assert.equal(calls.length, 2);
    assert.equal(setupState(renderer), "choose");
    assert.equal(liveRegion(renderer).props.role, "status");
  });

  it("guards duplicate actions while one invocation is in flight", async () => {
    const gate = deferred();
    const { invoke, calls } = makeInvoke((command) =>
      command === "setup_choose_local" ? gate.promise : "choose",
    );
    const renderer = await mount({ invoke });
    await flush();

    const choose = buttonByLabel(renderer, "Set up Local");
    await act(async () => {
      choose.props.onClick();
    });
    await flush();

    assert.equal(calls.length, 2, "exactly one start invocation");
    assert.equal(
      buttonByLabel(renderer, "Set up Local").props.disabled,
      true,
      "the started action is disabled",
    );
    assert.equal(
      buttonByLabel(renderer, "Continue with Hosted").props.disabled,
      true,
      "sibling mutations wait for the in-flight one",
    );
    assert.equal(
      buttonByLabel(renderer, "Quit").props.disabled,
      false,
      "Quit stays operable while another action is in flight",
    );
    // Even a programmatic second click is ignored, not just a pointer one.
    await act(async () => {
      choose.props.onClick();
    });
    await flush();
    assert.equal(calls.length, 2);

    await act(async () => {
      gate.resolve("starting");
    });
    await flush();
    assert.equal(setupState(renderer), "starting");
    for (const button of buttonList(renderer)) {
      assert.notEqual(button.props.disabled, true);
    }
  });

  it("keeps Quit operable during a hung setup action and drops its late result", async () => {
    const chooseGate = deferred();
    const { invoke, calls } = makeInvoke((command) => {
      if (command === "setup_choose_local") return chooseGate.promise;
      if (command === "setup_quit") return "runtime_invalid";
      return "choose";
    });
    const renderer = await mount({ invoke });
    await flush();

    await act(async () => {
      buttonByLabel(renderer, "Set up Local").props.onClick();
    });
    await flush();
    assert.equal(buttonByLabel(renderer, "Quit").props.disabled, false);

    await press(renderer, "Quit");
    assert.equal(setupState(renderer), "runtime_invalid");

    await act(async () => {
      chooseGate.resolve("choose");
    });
    await flush();
    assert.equal(
      setupState(renderer),
      "runtime_invalid",
      "a superseded mutation must not overwrite the newer quit result",
    );
    assert.deepEqual(
      calls.map((call) => call.command),
      ["setup_status", "setup_choose_local", "setup_quit"],
    );
  });
});

// ---------------------------------------------------------------------------
// Starting: bounded polling
// ---------------------------------------------------------------------------

describe("starting", () => {
  it("shows only Quit and never offers Hosted or Retry while starting", async () => {
    const { renderer } = await mountStatus("starting", {
      pollIntervalMs: 10_000,
      maxStartingPolls: 2,
    });

    assert.equal(setupState(renderer), "starting");
    assert.deepEqual(labels(renderer), ["Quit"]);
    assert.equal(liveRegion(renderer).props.role, "status");
    assert.match(textOf(liveRegion(renderer)), /starting/i);
  });

  it("polls setup_status without overlapping and stops on the next status", async () => {
    const gate = deferred();
    let poll = 0;
    const { invoke, calls } = makeInvoke((command) => {
      if (command !== "setup_status") return "unexpected";
      poll += 1;
      return poll === 1 ? "starting" : gate.promise;
    });
    const renderer = await mount({ invoke, pollIntervalMs: 5, maxStartingPolls: 10 });
    await flush();
    assert.equal(calls.length, 1);

    await waitFor(() => calls.length === 2, "first poll");
    // The poll is pending; more intervals must not stack another invoke.
    await sleep(40);
    assert.equal(calls.length, 2);
    assert.ok(calls.every((call) => call.args === undefined));

    await act(async () => {
      gate.resolve("choose");
    });
    await flush();
    assert.equal(setupState(renderer), "choose");
    assert.deepEqual(labels(renderer), [
      "Set up Local",
      "Continue with Hosted",
      "Quit",
    ]);

    const settled = calls.length;
    await sleep(40);
    assert.equal(calls.length, settled, "polling stopped after leaving starting");
  });

  it("stops an in-flight poll timer on unmount", async () => {
    const { invoke, calls } = makeInvoke(() => "starting");
    const renderer = await mount({
      invoke,
      pollIntervalMs: 50,
      maxStartingPolls: 100,
    });
    await flush();
    assert.equal(calls.length, 1);

    await act(async () => renderer.unmount());
    await sleep(150);
    assert.equal(calls.length, 1, "no poll after unmount");
  });

  it("fails closed with Retry when the bounded poll budget runs out", async () => {
    const { invoke, calls } = makeInvoke(() => "starting");
    const renderer = await mount({ invoke, pollIntervalMs: 2, maxStartingPolls: 3 });
    await flush();

    await waitFor(() => setupState(renderer) === "unverified", "poll budget");
    assert.equal(calls.length, 1 + 3);
    assert.deepEqual(labels(renderer), ["Retry", "Quit"]);
    assert.equal(liveRegion(renderer).props.role, "alert");
    assert.ok(!labels(renderer).some((label) => /hosted/i.test(label)));
  });

  it("fails closed when a poll returns an unknown status", async () => {
    let poll = 0;
    const { invoke } = makeInvoke(() => {
      poll += 1;
      return poll === 1 ? "starting" : "ready";
    });
    const renderer = await mount({ invoke, pollIntervalMs: 5, maxStartingPolls: 10 });
    await flush();

    await waitFor(() => setupState(renderer) === "unverified", "unknown poll status");
    assert.deepEqual(labels(renderer), ["Retry", "Quit"]);
  });

  it("stops polling at the first transport error", async () => {
    let poll = 0;
    const { invoke, calls } = makeInvoke(() => {
      poll += 1;
      if (poll === 1) return "starting";
      throw { code: "ipc_failed" };
    });
    const renderer = await mount({ invoke, pollIntervalMs: 5, maxStartingPolls: 10 });
    await flush();

    await waitFor(() => setupState(renderer) === "unverified", "poll transport error");
    const settled = calls.length;
    await sleep(40);
    assert.equal(calls.length, settled);
    assert.deepEqual(labels(renderer), ["Retry", "Quit"]);
  });
});

// ---------------------------------------------------------------------------
// In-flight arbitration: one absolute deadline, serialized mutations, and
// read-only status results that lose to anything newer.
// ---------------------------------------------------------------------------

describe("in-flight arbitration", () => {
  it("expires starting on an absolute deadline while an action is pending", async () => {
    // Quit hangs. Ticks must not reset the budget just because the mutation
    // still owns the window: the deadline is wall-clock, not tick-counted.
    const quitGate = deferred();
    const { invoke, calls } = makeInvoke((command) =>
      command === "setup_quit" ? quitGate.promise : "starting",
    );
    const renderer = await mount({
      invoke,
      pollIntervalMs: 5,
      maxStartingPolls: 100,
      startingDeadlineMs: 60,
    });
    await flush();
    assert.equal(setupState(renderer), "starting");

    await act(async () => {
      buttonByLabel(renderer, "Quit").props.onClick();
    });
    await flush();
    assert.equal(setupState(renderer), "starting");

    const readsBefore = calls.filter(
      (call) => call.command === "setup_status",
    ).length;
    await waitFor(
      () => setupState(renderer) === "unverified",
      "absolute deadline with a pending action",
    );
    assert.deepEqual(labels(renderer), ["Retry", "Quit"]);
    assert.equal(liveRegion(renderer).props.role, "alert");
    assert.equal(
      calls.filter((call) => call.command === "setup_status").length,
      readsBefore,
      "a status read must not start while the action owns the slot",
    );
  });

  it("expires starting when a status read never settles", async () => {
    // The read hangs. A tick-chained budget would wait on it forever; the
    // deadline timer is independent of the pending invoke.
    let reads = 0;
    const { invoke, calls } = makeInvoke(() => {
      reads += 1;
      return reads === 1 ? "starting" : new Promise(() => {});
    });
    const renderer = await mount({
      invoke,
      pollIntervalMs: 5,
      maxStartingPolls: 100,
      startingDeadlineMs: 60,
    });
    await flush();

    await waitFor(
      () => setupState(renderer) === "unverified",
      "deadline with a hung read",
    );
    assert.deepEqual(labels(renderer), ["Retry", "Quit"]);
    assert.doesNotMatch(renderedText(renderer), /hosted/i);
    assert.equal(calls.length, 2, "initial check plus one hung read");
  });

  it("discards a status read that lands while a quit is in flight", async () => {
    // Quit may overlap a cheap read that was already running (serializing Quit
    // behind a hung read would trap the user), but that read is stale.
    const pollGate = deferred();
    const quitGate = deferred();
    let reads = 0;
    const { invoke, calls } = makeInvoke((command) => {
      if (command === "setup_quit") return quitGate.promise;
      if (command === "setup_status") {
        reads += 1;
        return reads === 1 ? "starting" : pollGate.promise;
      }
      return "unexpected";
    });
    const renderer = await mount({
      invoke,
      pollIntervalMs: 5,
      maxStartingPolls: 100,
      startingDeadlineMs: 10_000,
    });
    await flush();
    await waitFor(() => reads === 2, "poll read in flight");

    await act(async () => {
      buttonByLabel(renderer, "Quit").props.onClick();
    });
    await flush();
    assert.equal(
      calls.filter((call) => call.command === "setup_quit").length,
      1,
      "Quit is not queued behind the read",
    );

    await act(async () => {
      pollGate.resolve("runtime_invalid");
    });
    await flush();
    assert.equal(
      setupState(renderer),
      "starting",
      "a stale read must not overwrite the pending quit",
    );

    const readsWhilePending = calls.filter(
      (call) => call.command === "setup_status",
    ).length;
    await sleep(30);
    assert.equal(
      calls.filter((call) => call.command === "setup_status").length,
      readsWhilePending,
      "no new read starts while the mutation is pending",
    );

    await act(async () => {
      quitGate.resolve("choose");
    });
    await flush();
    assert.equal(setupState(renderer), "choose");
    assert.deepEqual(labels(renderer), [
      "Set up Local",
      "Continue with Hosted",
      "Quit",
    ]);
  });

  it("ignores a late initial read that resolves after a newer action", async () => {
    const initialGate = deferred();
    const { invoke } = makeInvoke((command) =>
      command === "setup_status" ? initialGate.promise : "setup_busy",
    );
    const renderer = await mount({ invoke });
    await flush();
    assert.equal(setupState(renderer), "loading");

    await press(renderer, "Quit");
    assert.equal(setupState(renderer), "setup_busy");

    await act(async () => {
      initialGate.resolve("choose");
    });
    await flush();
    assert.equal(
      setupState(renderer),
      "setup_busy",
      "the late initial read must not overwrite the newer action result",
    );
    assert.ok(!labels(renderer).some((label) => /hosted/i.test(label)));
  });

  it("does not poll while the window is hidden", async () => {
    const hadDocument = "document" in globalThis;
    const previous = globalThis.document;
    Object.defineProperty(globalThis, "document", {
      value: { visibilityState: "hidden" },
      configurable: true,
      writable: true,
    });
    try {
      const { invoke, calls } = makeInvoke(() => "starting");
      const renderer = await mount({
        invoke,
        pollIntervalMs: 5,
        maxStartingPolls: 100,
        startingDeadlineMs: 5000,
      });
      await flush();
      assert.equal(calls.length, 1);

      await sleep(50);
      assert.equal(calls.length, 1, "no status read while hidden");
      assert.equal(setupState(renderer), "starting");
    } finally {
      if (hadDocument) {
        Object.defineProperty(globalThis, "document", {
          value: previous,
          configurable: true,
          writable: true,
        });
      } else {
        delete globalThis.document;
      }
    }
  });
});

// ---------------------------------------------------------------------------
// Status-only recovery
// ---------------------------------------------------------------------------

describe("status-only recovery", () => {
  const cases = [
    ["runtime_invalid", ["Retry", "Quit"]],
    ["setup_busy", ["Retry", "Quit"]],
    ["state_invalid", ["Retry", "Use Hosted for this launch", "Quit"]],
    [
      "model_access_unavailable",
      ["Retry", "Use Hosted for this launch", "Quit"],
    ],
    ["start_failed", ["Retry", "Use Hosted for this launch", "Quit"]],
    ["save_failed", ["Retry", "Use Hosted for this launch", "Quit"]],
  ];

  for (const [status, expected] of cases) {
    it(`renders ${status} as an alert with ${expected.join(", ")}`, async () => {
      const { renderer } = await mountStatus(status);

      assert.equal(setupState(renderer), status);
      assert.deepEqual(labels(renderer), expected);
      const live = liveRegion(renderer);
      assert.equal(live.props.role, "alert");
      assert.equal(live.props["aria-live"], "assertive");
      assert.equal(live.props["aria-atomic"], "true");
      assert.ok(textOf(live).length > 0);
    });
  }

  it("never offers Hosted for runtime_invalid, setup_busy, or starting", async () => {
    for (const status of ["runtime_invalid", "setup_busy", "starting"]) {
      const { renderer } = await mountStatus(status, {
        pollIntervalMs: 10_000,
        maxStartingPolls: 1,
      });
      assert.ok(
        !labels(renderer).some((label) => /hosted/i.test(label)),
        `${status} must not offer Hosted`,
      );
      await act(async () => renderer.unmount());
    }
  });

  it("maps retry to the frozen command and re-renders its status", async () => {
    const { invoke, calls } = makeInvoke((command) =>
      command === "setup_retry" ? "choose" : "start_failed",
    );
    const renderer = await mount({ invoke });
    await flush();
    await press(renderer, "Retry");

    assert.deepEqual(
      calls.map((call) => call.command),
      ["setup_status", "setup_retry"],
    );
    assert.equal(setupState(renderer), "choose");
    assert.ok(calls.every((call) => call.args === undefined));
  });

  it("treats a retry transport error as unverified, still without Hosted", async () => {
    const { invoke } = makeInvoke((command) => {
      if (command === "setup_retry") throw { message: "boom" };
      return "start_failed";
    });
    const renderer = await mount({ invoke });
    await flush();
    await press(renderer, "Retry");

    assert.equal(setupState(renderer), "unverified");
    assert.deepEqual(labels(renderer), ["Retry", "Quit"]);
    assert.doesNotMatch(renderedText(renderer), /boom/);
  });

  it("uses setup_quit for the quit action", async () => {
    const { invoke, calls } = makeInvoke(() => "runtime_invalid");
    const renderer = await mount({ invoke });
    await flush();
    await press(renderer, "Quit");
    assert.equal(calls.at(-1).command, "setup_quit");
    assert.equal(calls.at(-1).args, undefined);
  });
});

// ---------------------------------------------------------------------------
// Action mapping (pure)
// ---------------------------------------------------------------------------

describe("actionsFor", () => {
  it("keeps the Hosted escape hatch for exactly the four recoverable failures", () => {
    const hosted = STATUSES.filter((status) =>
      actionsFor({ kind: "status", status }).includes("use_hosted"),
    );
    assert.deepEqual(hosted, [
      "choose",
      "state_invalid",
      "model_access_unavailable",
      "start_failed",
      "save_failed",
    ]);
  });

  it("offers Retry everywhere except loading, choose, and starting", () => {
    const retry = STATUSES.filter((status) =>
      actionsFor({ kind: "status", status }).includes("retry"),
    );
    assert.deepEqual(retry, [
      "runtime_invalid",
      "state_invalid",
      "setup_busy",
      "model_access_unavailable",
      "start_failed",
      "save_failed",
    ]);
    assert.deepEqual(actionsFor({ kind: "loading" }), ["quit"]);
    assert.deepEqual(actionsFor({ kind: "unverified", reason: "transport" }), [
      "retry",
      "quit",
    ]);
  });

  it("always leaves Quit available", () => {
    const views = [
      { kind: "loading" },
      { kind: "unverified", reason: "transport" },
      { kind: "unverified", reason: "unexpected" },
      { kind: "unverified", reason: "timeout" },
      ...STATUSES.map((status) => ({ kind: "status", status })),
    ];
    for (const view of views) {
      assert.ok(actionsFor(view).includes("quit"), JSON.stringify(view));
    }
  });
});

// ---------------------------------------------------------------------------
// Copy posture: path-free, key-free, no raw transport detail
// ---------------------------------------------------------------------------

describe("copy posture", () => {
  it("renders no paths, URLs, keys, or rejection text in any view", async () => {
    const views = [
      ["loading", { kind: "loading" }],
      ...STATUSES.map((status) => [status, { kind: "status", status }]),
      ["unverified", { kind: "unverified", reason: "unexpected" }],
    ];

    for (const [name, view] of views) {
      let renderer;
      if (view.kind === "status") {
        ({ renderer } = await mountStatus(view.status, {
          pollIntervalMs: 10_000,
          maxStartingPolls: 1,
        }));
      } else if (view.kind === "loading") {
        const gate = deferred();
        const { invoke } = makeInvoke(() => gate.promise);
        renderer = await mount({ invoke });
      } else {
        const { invoke } = makeInvoke(() => ({ nope: true }));
        renderer = await mount({ invoke });
        await flush();
      }

      const text = renderedText(renderer);
      assert.doesNotMatch(text, /\//, `${name} copy carries a slash`);
      assert.doesNotMatch(text, /\\/, `${name} copy carries a backslash`);
      assert.doesNotMatch(text, /https?:/i, `${name} copy carries a URL`);
      assert.doesNotMatch(
        text,
        /\b(?:api[_ -]?key|token|secret|password|bearer|port)\b/i,
        `${name} copy carries a credential-shaped word`,
      );
      assert.doesNotMatch(
        text,
        /\.(?:json|log|toml|yaml|yml|db|sqlite)\b/i,
        `${name} copy carries a file name`,
      );
      await act(async () => renderer.unmount());
    }
  });
});

// ---------------------------------------------------------------------------
// Isolation: no chat bridge, only the five commands
// ---------------------------------------------------------------------------

describe("isolation", () => {
  it("imports no chat, bridge, or API surface", () => {
    const source = read("src/Setup.tsx");
    assert.doesNotMatch(source, /from\s+["']\.\/bridge["']/);
    assert.doesNotMatch(source, /from\s+["']\.\/api["']/);
    assert.doesNotMatch(source, /from\s+["']\.\/useChat["']/);
    assert.doesNotMatch(source, /from\s+["']\.\/chatEvents["']/);
    assert.doesNotMatch(source, /\bfetch\s*\(/);
    assert.doesNotMatch(source, /\bWebSocket\b/);
    assert.doesNotMatch(source, /\bEventSource\b/);
    assert.doesNotMatch(source, /bridge_/);
  });

  it("uses only the five frozen setup commands", () => {
    const source = read("src/Setup.tsx");
    const tokens = [...new Set([...source.matchAll(/setup_[a-z_]+/g)].map((match) => match[0]))];
    // Every `setup_*` token must be a command or a status; no sixth command
    // and no invented status may slip into this window.
    const unknown = tokens.filter(
      (token) => ![...COMMANDS, ...STATUSES].includes(token),
    );
    assert.deepEqual(unknown, []);
    for (const command of COMMANDS.slice(1)) {
      assert.ok(tokens.includes(command), `${command} missing`);
    }
  });

  it("passes no arguments to any command", () => {
    const source = read("src/Setup.tsx");
    const invocations = [...source.matchAll(/invokeRef\.current\(([^)]*)\)/g)];
    assert.ok(invocations.length > 0, "no invoke sites found");
    for (const [, args] of invocations) {
      assert.equal(args.trim().split(",").length, 1, `arguments at ${args}`);
    }
  });

  it("setup.html mounts the isolated component and stylesheet only", () => {
    const html = read("src/setup.html");
    assert.match(html, /<div id="root"><\/div>/);
    assert.match(html, /from\s+["']\.\/Setup\.tsx["']/);
    assert.match(html, /href="\.\/setup\.css"/);
    assert.doesNotMatch(html, /autoFocus|autofocus/i);
    assert.doesNotMatch(html, /main\.tsx|overlay|pet\.html/i);
  });

  it("vite builds the setup window as its own entry", () => {
    const config = read("vite.config.ts");
    assert.match(config, /setup:\s*["']src\/setup\.html["']/);
  });
});

// ---------------------------------------------------------------------------
// Accessibility
// ---------------------------------------------------------------------------

describe("accessibility", () => {
  it("uses native buttons, live status, and never steals focus", async () => {
    const { renderer } = await mountStatus("start_failed");
    for (const button of buttonList(renderer)) {
      assert.equal(button.type, "button");
      assert.equal(button.props.type, "button");
      assert.ok(textOf(button).length > 0);
    }
    const main = renderer.root.findAll((node) => node.type === "main");
    assert.equal(main.length, 1);
    const labelledBy = main[0].props["aria-labelledby"];
    assert.ok(labelledBy);
    assert.equal(
      renderer.root.findAll(
        (node) =>
          node.type === "h1" && node.props && node.props.id === labelledBy,
      ).length,
      1,
    );

    const source = read("src/Setup.tsx");
    assert.doesNotMatch(source, /autoFocus/);
    assert.doesNotMatch(source, /\.focus\s*\(/);
    assert.doesNotMatch(source, /document\.activeElement/);
  });

  it("announces every status change through the live region", async () => {
    const gate = deferred();
    const { invoke } = makeInvoke(() => gate.promise);
    const renderer = await mount({ invoke });

    const before = textOf(liveRegion(renderer));
    await act(async () => {
      gate.resolve("model_access_unavailable");
    });
    await flush();
    const after = textOf(liveRegion(renderer));
    assert.notEqual(before, after);
    assert.match(after, /model access/i);
    assert.equal(liveRegion(renderer).props["aria-atomic"], "true");
  });
});
