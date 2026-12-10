// Behavior suite for the isolated Linux setup window (`src/Setup.tsx`).
//
// The window owns first-run choice and startup recovery through five
// no-argument setup commands and eight status strings. Its provider-credential
// section adds `provider_key_status`, `provider_key_save`, and
// `provider_key_forget`. The recorder keeps those two call families in
// separate arrays so the setup assertions below stay exact. Nothing here may
// reach the chat bridge, and every failure path has to stay status-only: no
// paths, keys, URLs, or raw rejections in the setup copy.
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
let stageFor;
let setupProgress;
let providerIsRelevant;
let shouldMoveFocus;
let focusPlanFor;

before(async () => {
  React = await import("react");
  TestRenderer = await import("react-test-renderer");
  ({ act } = TestRenderer);
  ({
    default: Setup,
    parseSetupStatus,
    actionsFor,
    SETUP_STATUSES,
    stageFor,
    setupProgress,
    providerIsRelevant,
    shouldMoveFocus,
    focusPlanFor,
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

/**
 * Record every command + argument shape while answering from `handler`.
 * Setup calls stay in `calls` (so the original exact assertions hold);
 * credential calls go to `providerCalls` and are asserted in their own block.
 */
function makeInvoke(handler) {
  const calls = [];
  const providerCalls = [];
  const invoke = async (command, args) => {
    const record = { command, args };
    if (command.startsWith("provider_key_")) providerCalls.push(record);
    else calls.push(record);
    return handler(command, args, calls);
  };
  return { invoke, calls, providerCalls };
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

function renderedNodeText(node) {
  const parts = [];
  const walk = (current) => {
    if (current == null) return;
    if (typeof current === "string" || typeof current === "number") {
      parts.push(String(current));
      return;
    }
    if (Array.isArray(current)) {
      current.forEach(walk);
      return;
    }
    walk(current.children);
  };
  walk(node);
  return parts.join(" ").replace(/\s+/g, " ").trim();
}

function renderedText(renderer) {
  return renderedNodeText(renderer.toJSON());
}

function sectionByClass(renderer, className) {
  const matches = renderer.root.findAll(
    (node) => node.props && node.props.className === className,
  );
  assert.equal(matches.length, 1, `expected one .${className} section`);
  return matches[0];
}

const setupCard = (renderer) => sectionByClass(renderer, "setup-card");
const providerCard = (renderer) => sectionByClass(renderer, "provider-card");
/** Absence needs a count, not the exactly-one helper above. */
const providerCardCount = (renderer) =>
  renderer.root.findAll(
    (node) => node.props && node.props.className === "provider-card",
  ).length;

/** Setup copy only: the credential section deliberately carries URLs. */
const setupText = (renderer) => renderedNodeText(setupCard(renderer));

function buttonList(renderer) {
  return renderer.root.findAll((node) => node.type === "button");
}

/** Setup action buttons only; provider buttons are found explicitly below. */
function setupButtonList(renderer) {
  return setupCard(renderer).findAll((node) => node.type === "button");
}

function labels(renderer) {
  return setupButtonList(renderer).map(textOf);
}

function buttonByLabel(renderer, label) {
  const matches = setupButtonList(renderer).filter(
    (node) => textOf(node) === label,
  );
  assert.equal(matches.length, 1, `expected exactly one "${label}" button`);
  return matches[0];
}

function providerButtonByLabel(renderer, label) {
  const matches = providerCard(renderer)
    .findAll((node) => node.type === "button")
    .filter((node) => textOf(node) === label);
  assert.equal(matches.length, 1, `expected exactly one provider "${label}" button`);
  return matches[0];
}

function providerField(renderer, name) {
  const matches = providerCard(renderer).findAll(
    (node) => node.props && node.props["data-provider-field"] === name,
  );
  assert.equal(matches.length, 1, `expected provider field "${name}"`);
  return matches[0];
}

async function fillProviderField(renderer, name, value) {
  await act(async () => {
    providerField(renderer, name).props.onChange({ target: { value } });
  });
  await flush();
}

function providerState(renderer) {
  return providerCard(renderer).props["data-provider-state"];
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
    for (const button of setupButtonList(renderer)) {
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
// Progress header: a step reading derived from existing state, never a new
// field on the wire.
// ---------------------------------------------------------------------------

describe("progress header", () => {
  const CONFIGURED = {
    kind: "configured",
    service: "openrouter",
    model: "auto",
  };
  const EMPTY = { kind: "empty" };

  it("folds the existing views into four stages", () => {
    assert.equal(stageFor({ kind: "loading" }), "checking");
    assert.equal(stageFor({ kind: "status", status: "choose" }), "ready");
    assert.equal(stageFor({ kind: "status", status: "starting" }), "starting");
    assert.equal(
      stageFor({ kind: "unverified", reason: "transport" }),
      "recovery",
    );
    for (const status of [
      "runtime_invalid",
      "state_invalid",
      "setup_busy",
      "model_access_unavailable",
      "start_failed",
      "save_failed",
    ]) {
      assert.equal(stageFor({ kind: "status", status }), "recovery", status);
    }
  });

  it("labels the rail Provider, Start, Ready and marks where the user is", () => {
    const choose = setupProgress({ kind: "status", status: "choose" }, EMPTY);
    assert.deepEqual(
      choose.steps.map((step) => step.label),
      ["Provider", "Start", "Ready"],
    );
    assert.equal(choose.stage, "ready");
    assert.equal(choose.step, 2);
    assert.equal(choose.total, 3);
    assert.equal(choose.caption, "Step 2 of 3 · Start");
    // Provider is optional: Hosted never needs it.
    assert.deepEqual(
      choose.steps.map((step) => step.state),
      ["optional", "current", "upcoming"],
    );

    const configured = setupProgress(
      { kind: "status", status: "choose" },
      CONFIGURED,
    );
    assert.deepEqual(
      configured.steps.map((step) => step.state),
      ["done", "current", "upcoming"],
    );
    assert.equal(configured.caption, choose.caption, "caption does not jump");

    const starting = setupProgress(
      { kind: "status", status: "starting" },
      EMPTY,
    );
    assert.equal(starting.stage, "starting");
    assert.deepEqual(
      starting.steps.map((step) => step.state),
      ["optional", "current", "upcoming"],
    );
    assert.equal(starting.caption, choose.caption);

    const recovery = setupProgress(
      { kind: "status", status: "start_failed" },
      EMPTY,
    );
    assert.equal(recovery.stage, "recovery");
    assert.equal(recovery.caption, "Recovery");
    assert.equal(recovery.step, 2);
    assert.deepEqual(
      recovery.steps.map((step) => step.state),
      ["optional", "failed", "upcoming"],
    );

    const model = setupProgress(
      { kind: "status", status: "model_access_unavailable" },
      EMPTY,
    );
    assert.deepEqual(
      model.steps.map((step) => step.state),
      ["failed", "failed", "upcoming"],
      "lost model access marks the provider node too",
    );

    const unverified = setupProgress(
      { kind: "unverified", reason: "timeout" },
      { kind: "unavailable" },
    );
    assert.equal(unverified.caption, "Recovery");
    assert.deepEqual(
      unverified.steps.map((step) => step.state),
      ["optional", "failed", "upcoming"],
    );

    const loading = setupProgress({ kind: "loading" }, { kind: "checking" });
    assert.equal(loading.stage, "checking");
    assert.equal(loading.caption, "Step 1 of 3 · Provider");
    assert.deepEqual(
      loading.steps.map((step) => step.state),
      ["current", "upcoming", "upcoming"],
    );
  });

  it("renders the caption and rail inside the setup card", async () => {
    const { renderer } = await mountStatus("choose");
    const card = setupCard(renderer);

    assert.equal(card.props["data-setup-stage"], "ready");
    assert.equal(card.props["data-setup-step"], 2);

    const captions = card.findAll(
      (node) => node.props && node.props["data-setup-caption"] !== undefined,
    );
    assert.equal(captions.length, 1);
    assert.equal(textOf(captions[0]), "Step 2 of 3 · Start");

    const steps = card.findAll(
      (node) => node.props && node.props["data-step"] !== undefined,
    );
    assert.deepEqual(
      steps.map((step) => textOf(step)),
      ["Provider", "Start", "Ready"],
    );
    assert.deepEqual(
      steps.map((step) => step.props["data-step-state"]),
      ["optional", "current", "upcoming"],
    );

    // The caption is the announced copy; the rail is its visual companion and
    // must not be read out twice.
    const lists = card.findAll((node) => node.type === "ol");
    assert.equal(lists.length, 1);
    assert.equal(lists[0].props["aria-hidden"], "true");
    assert.equal(liveRegion(renderer).props["data-setup-state"], "choose");
  });

  it("keeps the step reading stable from choose into starting", async () => {
    const gate = deferred();
    const { invoke } = makeInvoke((command) =>
      command === "setup_choose_local" ? gate.promise : "choose",
    );
    const renderer = await mount({
      invoke,
      pollIntervalMs: 10_000,
      maxStartingPolls: 1,
    });
    await flush();

    const caption = () =>
      textOf(
        setupCard(renderer).findAll(
          (node) =>
            node.props && node.props["data-setup-caption"] !== undefined,
        )[0],
      );
    assert.equal(caption(), "Step 2 of 3 · Start");

    await act(async () => {
      buttonByLabel(renderer, "Set up Local").props.onClick();
    });
    await flush();
    await act(async () => {
      gate.resolve("starting");
    });
    await flush();

    assert.equal(setupState(renderer), "starting");
    assert.equal(caption(), "Step 2 of 3 · Start");
    assert.equal(
      setupCard(renderer).props["data-setup-stage"],
      "starting",
    );
  });

  it("does not extend the live-region contract with the caption", async () => {
    const { renderer } = await mountStatus("start_failed");
    const live = liveRegion(renderer);
    assert.equal(live.props.role, "alert");
    assert.equal(textOf(live), "Kelp could not start the local runtime.");
    assert.equal(
      live.props["data-setup-state"],
      "start_failed",
      "the caption never becomes a second live region",
    );
  });
});

// ---------------------------------------------------------------------------
// Progressive disclosure: the credential card appears only where it helps.
// ---------------------------------------------------------------------------

describe("progressive disclosure", () => {
  const RELEVANT = [
    "choose",
    "state_invalid",
    "model_access_unavailable",
    "start_failed",
    "save_failed",
  ];

  it("tracks the states that still offer a fix", () => {
    for (const status of STATUSES) {
      assert.equal(
        providerIsRelevant({ kind: "status", status }),
        RELEVANT.includes(status),
        status,
      );
    }
    assert.equal(providerIsRelevant({ kind: "loading" }), false);
    for (const reason of ["transport", "unexpected", "timeout"]) {
      assert.equal(providerIsRelevant({ kind: "unverified", reason }), false);
    }
    // Derived from the setup contract, not from a second list: the card shows
    // exactly where Hosted is offered.
    for (const status of STATUSES) {
      assert.equal(
        providerIsRelevant({ kind: "status", status }),
        actionsFor({ kind: "status", status }).includes("use_hosted"),
        status,
      );
    }
  });

  it("shows the credential card where credentials can still help", async () => {
    for (const status of RELEVANT) {
      const { renderer } = await mountStatus(status);
      assert.equal(providerCardCount(renderer), 1, status);
      assert.equal(providerCard(renderer).props["data-provider-state"], "unavailable");
      await act(async () => renderer.unmount());
    }
  });

  it("hides it while starting and during failures credentials cannot fix", async () => {
    for (const status of ["starting", "runtime_invalid", "setup_busy"]) {
      const { renderer } = await mountStatus(status, {
        pollIntervalMs: 10_000,
        maxStartingPolls: 1,
      });
      assert.equal(providerCardCount(renderer), 0, status);
      await act(async () => renderer.unmount());
    }

    const { invoke } = makeInvoke(() => {
      throw { message: "no transport" };
    });
    const renderer = await mount({ invoke });
    await flush();
    assert.equal(setupState(renderer), "unverified");
    assert.equal(providerCardCount(renderer), 0);
  });

  it("still reads provider status when the card is hidden", async () => {
    const { invoke, providerCalls } = makeInvoke((command) =>
      command === "provider_key_status" ? { configured: false } : "starting",
    );
    const renderer = await mount({
      invoke,
      pollIntervalMs: 10_000,
      maxStartingPolls: 1,
    });
    await flush();

    assert.equal(providerCardCount(renderer), 0);
    assert.deepEqual(
      providerCalls.map((call) => call.command),
      ["provider_key_status"],
      "hiding the card is presentation, not a skipped check",
    );
    assert.ok(providerCalls.every((call) => call.args === undefined));
  });
});

// ---------------------------------------------------------------------------
// Recovery hierarchy: stable, ordered actions with one clear primary.
// ---------------------------------------------------------------------------

describe("recovery hierarchy", () => {
  const RECOVERY = [
    "runtime_invalid",
    "setup_busy",
    "state_invalid",
    "model_access_unavailable",
    "start_failed",
    "save_failed",
  ];
  const ORDER = ["Retry", "Use Hosted for this launch", "Quit"];

  const primaryButtons = (renderer) =>
    setupButtonList(renderer).filter((button) =>
      /setup-button--primary/.test(button.props.className),
    );

  it("keeps recovery actions in the same order, with Quit last", async () => {
    for (const status of RECOVERY) {
      const { renderer } = await mountStatus(status);
      const rendered = labels(renderer);
      const indexes = rendered.map((label) => ORDER.indexOf(label));
      assert.ok(
        indexes.every((index) => index >= 0),
        `${status} rendered ${rendered.join(", ")}`,
      );
      assert.deepEqual(
        indexes,
        [...indexes].sort((left, right) => left - right),
        `${status} keeps the contract order`,
      );
      assert.equal(rendered.at(-1), "Quit", `${status} quits last`);
      await act(async () => renderer.unmount());
    }
  });

  it("exposes exactly one primary per forward state", async () => {
    const { renderer: choose } = await mountStatus("choose");
    assert.deepEqual(primaryButtons(choose).map(textOf), ["Set up Local"]);

    for (const status of RECOVERY) {
      const { renderer } = await mountStatus(status);
      assert.deepEqual(primaryButtons(renderer).map(textOf), ["Retry"], status);
      assert.equal(focusPlanFor({ kind: "status", status }), "primary");
      await act(async () => renderer.unmount());
    }

    // Starting has no forward action: the escape hatch is the only control,
    // and it stays quiet rather than pretending to be the next step.
    const { renderer: starting } = await mountStatus("starting", {
      pollIntervalMs: 10_000,
      maxStartingPolls: 1,
    });
    assert.deepEqual(primaryButtons(starting), []);
    assert.deepEqual(labels(starting), ["Quit"]);
    assert.match(
      setupButtonList(starting)[0].props.className,
      /setup-button--quiet/,
    );
  });

  it("keeps Hosted secondary and Quit quiet wherever they appear", async () => {
    for (const status of ["choose", ...RECOVERY]) {
      const { renderer } = await mountStatus(status);
      const hosted = setupButtonList(renderer).filter(
        (button) => textOf(button) === "Use Hosted for this launch",
      );
      for (const button of hosted) {
        assert.match(button.props.className, /setup-button--secondary/);
        assert.doesNotMatch(button.props.className, /setup-button--primary/);
      }
      for (const button of setupButtonList(renderer).filter(
        (node) => textOf(node) === "Quit",
      )) {
        assert.match(button.props.className, /setup-button--quiet/);
      }
      await act(async () => renderer.unmount());
    }
  });

  it("reserves one caveat slot that Hosted always describes", async () => {
    const { renderer } = await mountStatus("choose");
    const hosted = buttonByLabel(renderer, "Continue with Hosted");
    const described = renderer.root.findAll(
      (node) =>
        node.props && node.props.id === hosted.props["aria-describedby"],
    );
    assert.equal(described.length, 1);
    assert.equal(described[0].props.className, "setup-note-slot");
    assert.match(textOf(described[0]), /does not save/i);

    // A state without a caveat keeps the same slot, empty: no height change.
    const { renderer: busy } = await mountStatus("setup_busy");
    const slots = setupCard(busy).findAll(
      (node) => node.props && node.props.id === "setup-note",
    );
    assert.equal(slots.length, 1);
    assert.equal(slots[0].props.className, "setup-note-slot");
    assert.equal(textOf(slots[0]), "");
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

      const text = setupText(renderer);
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
    // Focus is moved on purpose now, so the old "no focus calls at all" proxy
    // is replaced by the stronger contract: exactly one guarded call site that
    // runs after a state entry and skips fields the user is typing in.
    const focusCalls = source.match(/\.focus\?\.\(/g) ?? [];
    assert.equal(focusCalls.length, 1, "exactly one guarded focus call");
    assert.match(source, /shouldMoveFocus\(\s*document\.activeElement/);
    assert.match(source, /focusPlanFor\(view\)/);

    // The guard itself: typing is never interrupted, anything else is fair game.
    for (const tagName of ["INPUT", "SELECT", "TEXTAREA", "input"]) {
      assert.equal(shouldMoveFocus({ tagName }), false, `${tagName} keeps focus`);
    }
    assert.equal(shouldMoveFocus({ tagName: "DIV", isContentEditable: true }), false);
    assert.equal(shouldMoveFocus({ tagName: "BODY" }), true);
    assert.equal(shouldMoveFocus({ tagName: "BUTTON" }), true);
    assert.equal(shouldMoveFocus(null), true);
    assert.equal(shouldMoveFocus(undefined), true);

    // The heading is programmatically focusable, and recovery lands on Retry.
    const heading = renderer.root.findAll((node) => node.type === "h1");
    assert.equal(heading.length, 1);
    assert.equal(heading[0].props.tabIndex, -1);
    assert.equal(focusPlanFor({ kind: "status", status: "start_failed" }), "primary");
    assert.equal(focusPlanFor({ kind: "unverified", reason: "timeout" }), "primary");
    assert.equal(focusPlanFor({ kind: "status", status: "choose" }), "heading");
    assert.equal(focusPlanFor({ kind: "status", status: "starting" }), "heading");
    assert.equal(focusPlanFor({ kind: "loading" }), "heading");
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

// ---------------------------------------------------------------------------
// Provider credentials
// ---------------------------------------------------------------------------

describe("provider credentials", () => {
  const EMPTY_STATUS = {
    configured: false,
    service: null,
    model: null,
    base_url: null,
    masked: null,
  };

  const configuredStatus = (service = "openrouter", model = "auto") => ({
    configured: true,
    service,
    model,
    base_url: "https://openrouter.ai/api/v1",
    masked: "****",
  });

  const fields = (renderer, name) =>
    providerCard(renderer).findAll(
      (node) => node.props && node.props["data-provider-field"] === name,
    );

  const forgetButtons = (renderer) =>
    providerCard(renderer)
      .findAll((node) => node.type === "button")
      .filter((node) => textOf(node) === "Forget");

  const providerText = (renderer) => renderedNodeText(providerCard(renderer));

  async function mountProvider(handler) {
    const { invoke, calls, providerCalls } = makeInvoke((command, args) => {
      if (command === "setup_status") return "choose";
      return handler(command, args);
    });
    const renderer = await mount({ invoke });
    await flush();
    return { renderer, calls, providerCalls };
  }

  it("forwards the save payload through the real Tauri seam", () => {
    const source = read("src/Setup.tsx");
    assert.match(
      source,
      /async function invokeSetup\([\s\S]*?args\?: Record<string, unknown>/,
    );
    assert.match(source, /invoke\(command, args\)/);
  });

  it("saves the exact service, base URL, model and key once, then clears the key", async () => {
    const KEY = "sk-unit-secret-9271";
    const MODEL = "gpt-4o-mini";
    const { renderer, providerCalls } = await mountProvider((command) =>
      command === "provider_key_status"
        ? EMPTY_STATUS
        : configuredStatus("openrouter", MODEL),
    );

    assert.equal(providerState(renderer), "empty");
    assert.equal(forgetButtons(renderer).length, 0);
    await fillProviderField(renderer, "model", MODEL);
    await fillProviderField(renderer, "key", KEY);

    await act(async () => {
      providerButtonByLabel(renderer, "Save").props.onClick();
    });
    await flush();

    const saves = providerCalls.filter(
      (call) => call.command === "provider_key_save",
    );
    assert.equal(saves.length, 1, "exactly one save request");
    const args = saves[0].args;
    assert.equal(Object.keys(args).length, 4, "exact payload shape");
    assert.ok(args.service === "openrouter", "save service is openrouter");
    assert.ok(
      args.baseUrl === "https://openrouter.ai/api/v1",
      "save baseUrl is the OpenRouter preset",
    );
    assert.ok(args.model === MODEL, "save model is the entered model");
    assert.ok(args.key === KEY, "save key is the entered key");

    assert.equal(providerField(renderer, "key").props.value, "");
    assert.ok(!providerText(renderer).includes(KEY), "key absent from DOM text");
    assert.equal(providerState(renderer), "configured");
    assert.equal(forgetButtons(renderer).length, 1);
  });

  it("shows the base URL field only for Custom and sends the custom URL", async () => {
    const URL = "https://proxy.internal.example/v1";
    const KEY = "sk-custom-4821";
    const { renderer, providerCalls } = await mountProvider((command) =>
      command === "provider_key_status"
        ? EMPTY_STATUS
        : configuredStatus("custom", "custom-model"),
    );

    assert.equal(fields(renderer, "base-url").length, 0);
    await act(async () => {
      providerField(renderer, "service").props.onChange({
        target: { value: "custom" },
      });
    });
    await flush();
    assert.equal(fields(renderer, "base-url").length, 1);

    await fillProviderField(renderer, "base-url", URL);
    await fillProviderField(renderer, "model", "custom-model");
    await fillProviderField(renderer, "key", KEY);
    await act(async () => {
      providerButtonByLabel(renderer, "Save").props.onClick();
    });
    await flush();

    const save = providerCalls.find(
      (call) => call.command === "provider_key_save",
    );
    assert.ok(save, "save was invoked");
    assert.ok(save.args.service === "custom", "service is custom");
    assert.ok(save.args.baseUrl === URL, "custom URL is sent verbatim");

    await act(async () => {
      providerField(renderer, "service").props.onChange({
        target: { value: "ollama" },
      });
    });
    await flush();
    assert.equal(fields(renderer, "base-url").length, 0);
  });

  it("fails closed on malformed status without echoing the payload", async () => {
    const malformed = [
      { configured: "yes", service: "openrouter", masked: "****" },
      configuredStatus("unknown-service"),
      { configured: true, service: "openai", model: 7, masked: "****" },
      null,
      "ready",
    ];
    for (const status of malformed) {
      const { renderer } = await mountProvider(() => status);
      assert.equal(providerState(renderer), "unavailable");
      const text = providerText(renderer);
      assert.ok(!/yes|unknown-service|\b7\b|ready/.test(text), "no raw payload");
      assert.ok(!text.includes("https://"), "no URL from the payload");
      await act(async () => renderer.unmount());
    }
  });

  it("fails closed on a rejected status read without echoing the rejection", async () => {
    const { renderer } = await mountProvider(() => {
      throw { message: "ipc failure at /home/ansh/.local/kelp/state.json" };
    });
    assert.equal(providerState(renderer), "unavailable");
    const text = providerText(renderer);
    assert.ok(!text.includes("ipc failure"), "no rejection text");
    assert.ok(!text.includes("/home/"), "no path from the rejection");
    assert.equal(forgetButtons(renderer).length, 0);
  });

  it("fails closed on a rejected save, clears the key, and echoes nothing", async () => {
    const KEY = "sk-rejected-6621";
    const { renderer, providerCalls } = await mountProvider((command) => {
      if (command === "provider_key_status") return EMPTY_STATUS;
      throw { message: `boom key=${KEY} /home/ansh/state` };
    });

    await fillProviderField(renderer, "model", "gpt-4o-mini");
    await fillProviderField(renderer, "key", KEY);
    await act(async () => {
      providerButtonByLabel(renderer, "Save").props.onClick();
    });
    await flush();

    assert.equal(
      providerCalls.filter((call) => call.command === "provider_key_save")
        .length,
      1,
    );
    assert.equal(providerState(renderer), "unavailable");
    assert.equal(providerField(renderer, "key").props.value, "");
    const text = providerText(renderer);
    assert.ok(!text.includes(KEY), "no key in rendered copy");
    assert.ok(!text.includes("boom"), "no rejection text");
    assert.ok(!text.includes("/home/"), "no path from the rejection");
  });

  it("offers Forget only when configured and clears state on success", async () => {
    const { renderer, providerCalls } = await mountProvider((command) =>
      command === "provider_key_status" ? configuredStatus() : undefined,
    );

    assert.equal(providerState(renderer), "configured");
    assert.equal(forgetButtons(renderer).length, 1);
    assert.match(providerText(renderer), /openrouter/i);
    assert.match(providerText(renderer), /\*\*\*\*/);

    await act(async () => {
      forgetButtons(renderer)[0].props.onClick();
    });
    await flush();

    assert.deepEqual(
      providerCalls.map((call) => call.command),
      ["provider_key_status", "provider_key_forget"],
    );
    assert.equal(providerCalls[1].args, undefined);
    assert.equal(providerState(renderer), "empty");
    assert.equal(forgetButtons(renderer).length, 0);
  });

  it("does not offer Forget when no credential is configured", async () => {
    const { renderer } = await mountProvider(() => EMPTY_STATUS);
    assert.equal(providerState(renderer), "empty");
    assert.equal(forgetButtons(renderer).length, 0);
  });

  it("disables Save while pending and ignores a duplicate click", async () => {
    const gate = deferred();
    const { renderer, calls, providerCalls } = await mountProvider((command) => {
      if (command === "provider_key_status") return EMPTY_STATUS;
      return gate.promise;
    });

    await fillProviderField(renderer, "model", "gpt-4o-mini");
    await fillProviderField(renderer, "key", "sk-pending-1188");
    const save = providerButtonByLabel(renderer, "Save");
    await act(async () => {
      save.props.onClick();
    });
    await flush();

    assert.equal(providerButtonByLabel(renderer, "Save").props.disabled, true);
    const savesBefore = providerCalls.filter(
      (call) => call.command === "provider_key_save",
    ).length;
    const readsBefore = providerCalls.filter(
      (call) => call.command === "provider_key_status",
    ).length;

    // A stale button reference still carries the same handler: the ref guard,
    // not just the disabled attribute, has to reject the second call.
    await act(async () => {
      save.props.onClick();
    });
    await flush();
    assert.equal(
      providerCalls.filter((call) => call.command === "provider_key_save")
        .length,
      savesBefore,
      "the duplicate click sent nothing",
    );
    assert.equal(
      providerCalls.filter((call) => call.command === "provider_key_status")
        .length,
      readsBefore,
      "no status read starts while the mutation is pending",
    );
    assert.equal(calls.length, 1, "setup status reads are untouched");

    await act(async () => {
      gate.resolve(configuredStatus());
    });
    await flush();
    assert.equal(providerState(renderer), "configured");
    assert.equal(providerButtonByLabel(renderer, "Save").props.disabled, false);
  });

  it("summarises service, model and state without echoing the payload", async () => {
    const pill = (renderer) => {
      const matches = providerCard(renderer).findAll(
        (node) => node.props && node.props.className === "provider-pill",
      );
      assert.equal(matches.length, 1, "one state pill");
      return textOf(matches[0]);
    };

    const { renderer: empty } = await mountProvider(() => EMPTY_STATUS);
    assert.equal(pill(empty), "Not configured");

    const { renderer: configured } = await mountProvider((command) =>
      command === "provider_key_status"
        ? configuredStatus("openai", "gpt-4o-mini")
        : undefined,
    );
    assert.equal(pill(configured), "Configured");
    assert.match(providerText(configured), /OpenAI/);
    assert.match(providerText(configured), /Model: gpt-4o-mini/);
    assert.match(providerText(configured), /\*\*\*\*/);

    const { renderer: broken } = await mountProvider(() => ({
      configured: "yes",
    }));
    assert.equal(pill(broken), "Unavailable");
  });

  it("keeps the key out of every rendered state and clears the field", async () => {
    const KEY = "sk-zero-9911";
    const { renderer } = await mountProvider((command) =>
      command === "provider_key_status"
        ? EMPTY_STATUS
        : configuredStatus("openrouter", "auto"),
    );

    await fillProviderField(renderer, "key", KEY);
    assert.equal(
      providerField(renderer, "key").props.value,
      KEY,
      "the field holds what was typed",
    );
    assert.ok(
      !providerText(renderer).includes(KEY),
      "the key is never copy while typing",
    );

    await fillProviderField(renderer, "model", "auto");
    await act(async () => {
      providerButtonByLabel(renderer, "Save").props.onClick();
    });
    await flush();

    assert.equal(
      providerField(renderer, "key").props.value,
      "",
      "the field is cleared after save",
    );
    assert.ok(!providerText(renderer).includes(KEY));
    assert.ok(
      !renderedText(renderer).includes(KEY),
      "the key is absent from the whole window",
    );
    assert.match(providerText(renderer), /configured/i);
  });

  it("points the key field at the write-only note", async () => {
    const { renderer } = await mountProvider(() => EMPTY_STATUS);
    const key = providerField(renderer, "key");
    assert.equal(key.props.type, "password");
    const described = providerCard(renderer).findAll(
      (node) => node.props && node.props.id === key.props["aria-describedby"],
    );
    assert.equal(described.length, 1);
    assert.match(textOf(described[0]), /write-only/i);
  });
});

// ---------------------------------------------------------------------------
// Layout stability and motion: reserved slots, short CSS transitions, and a
// reduced-motion opt-out. These read the stylesheet directly because the test
// renderer has no layout engine.
// ---------------------------------------------------------------------------

describe("layout stability and motion", () => {
  const css = read("src/setup.css");

  it("reserves space for every message slot", () => {
    for (const selector of [
      ".setup-title",
      ".setup-status",
      ".setup-detail",
      ".setup-note-slot",
      ".provider-summary",
    ]) {
      const rule = css.match(
        new RegExp(`${selector.replace(/\./g, "\\.")}\\s*\\{([^}]*)\\}`),
      );
      assert.ok(rule, `${selector} is declared`);
      assert.match(rule[1], /min-height/, `${selector} reserves height`);
    }
  });

  it("keeps one card width so the two sections line up", () => {
    assert.match(
      css,
      /\.setup-card,\s*\.provider-card\s*\{[^}]*width:\s*min\(100%,\s*460px\)/,
    );
    assert.match(
      css,
      /\.setup-card\s*\{[^}]*padding:\s*clamp\(20px/,
    );
  });

  it("anchors the stack to the top so the card never moves", () => {
    assert.match(css, /\.setup\s*\{[^}]*height:\s*100%/);
    assert.match(css, /\.setup\s*\{[^}]*overflow-y:\s*auto/);
    assert.match(css, /\.setup\s*\{[^}]*flex-direction:\s*column/);
    assert.doesNotMatch(css, /margin-top:\s*auto/);
    assert.doesNotMatch(css, /margin-bottom:\s*auto/);
  });

  it("keeps every transition at or under 200 ms", () => {
    const values = [...css.matchAll(/transition(?:-duration)?:\s*([^;]+);/g)].map(
      (match) => match[1],
    );
    assert.ok(values.length > 0, "transitions are declared");
    let checked = 0;
    for (const value of values) {
      for (const [, amount, unit] of value.matchAll(
        /(\d+(?:\.\d+)?)(ms|s)\b/g,
      )) {
        const ms = unit === "s" ? Number(amount) * 1000 : Number(amount);
        assert.ok(ms <= 200, `${ms}ms transition is longer than 200ms`);
        checked += 1;
      }
    }
    assert.ok(checked > 0, "transitions declare durations");
  });

  it("switches transitions and animations off under reduced motion", () => {
    const block = css.match(
      /@media\s*\(prefers-reduced-motion:\s*reduce\)\s*\{([\s\S]*)\}\s*$/,
    );
    assert.ok(block, "a reduced-motion block closes the stylesheet");
    assert.match(block[1], /transition:\s*none/);
    assert.match(block[1], /animation:\s*none/);
    assert.match(block[1], /\.setup-spinner/, "the spinner is covered");
    assert.match(
      block[1],
      /border-top-color/,
      "the spinner keeps a static mark",
    );
  });

  it("does not animate the live region out of legibility", () => {
    const rule = css.match(/\.setup-live\s*\{([^}]*)\}/);
    assert.ok(rule);
    const transition = rule[1].match(/transition:\s*([^;]+);/);
    assert.ok(transition, "the live line transitions");
    assert.doesNotMatch(transition[1], /opacity|transform/);
  });
});
