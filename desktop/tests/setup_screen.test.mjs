// The setup screen and its hook (#83), rendered in Node with no Rust: the
// real SetupScreen.tsx (compiled by helpers/tsx_loader.mjs) and the real
// useSetup, driven by hand-built drivers and by every fake-driver scenario.
//
// What is pinned here:
// - malformed status stays fail-closed, whatever its source;
// - Quit stays available while another action is pending;
// - Hosted is sent only where the screen offers it, never from a failure;
// - with no push channel the page polls, so the integration need not have
//   the proposed `setup-status` event.

import { createRequire, register } from "node:module";
import { describe, it, before, afterEach, mock } from "node:test";
import assert from "node:assert/strict";

// See use_viewer.test.mjs: React 19 needs the dev bundle for `act`.
process.env.NODE_ENV = "test";
register(new URL("./helpers/tsx_loader.mjs", import.meta.url));
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

// React 19 silently ignores setState on an unmounted component, so the
// post-unmount refusal guard needs a test seam. Wrapping React's `useState`
// before useSetup.ts is imported records only useSetup's setters, and only
// while `observeSetters.on` is set; the wrapper otherwise delegates to React
// unchanged, so no production code is altered.
const reactExports = createRequire(import.meta.url)("react");
const realUseState = reactExports.useState;
const observedSetters = [];
const observeSetters = { on: false };
reactExports.useState = function observedUseState(initial) {
  const [value, setValue] = realUseState(initial);
  if (observeSetters.on && new Error().stack?.includes("useSetup.ts")) {
    const record = { calls: 0 };
    observedSetters.push(record);
    return [value, (next) => {
      record.calls += 1;
      return setValue(next);
    }];
  }
  return [value, setValue];
};

let React;
let TestRenderer;
let SetupScreen;
let useSetup;
let fakeSetupDriver;
let FAKE_SCENARIOS;
let UNKNOWN_FAILURE;

before(async () => {
  React = await import("react");
  TestRenderer = await import("react-test-renderer");
  ({ default: SetupScreen } = await import("../src/SetupScreen.tsx"));
  ({ useSetup } = await import("../src/useSetup.ts"));
  ({ fakeSetupDriver, FAKE_SCENARIOS } = await import("../src/setupFake.ts"));
  ({ UNKNOWN_FAILURE } = await import("../src/setup.ts"));
});

const { act } = await import("react-test-renderer");

// Every mount is torn down after its test, pass or fail, so a failed
// assertion can never leave a polling timer holding the process open.
const mounted = new Set();
afterEach(async () => {
  for (const renderer of mounted) {
    await act(async () => renderer.unmount());
  }
  mounted.clear();
});
const wait = (ms) => act(() => new Promise((resolve) => setTimeout(resolve, ms)));

/** A driver whose every answer the test controls. */
function manualDriver({ events = true } = {}) {
  const listeners = new Set();
  const statusCalls = [];
  const sends = [];
  const driver = {
    status: () =>
      new Promise((resolve, reject) => {
        statusCalls.push({ resolve, reject });
      }),
    send: (action) =>
      new Promise((resolve, reject) => {
        sends.push({ action, resolve, reject });
      }),
  };
  if (events) {
    driver.subscribe = (handler) => {
      listeners.add(handler);
      return () => listeners.delete(handler);
    };
  }
  return {
    driver,
    statusCalls,
    sends,
    sentActions: () => sends.map((s) => s.action),
    push: (status) => listeners.forEach((listener) => listener(status)),
    listenerCount: () => listeners.size,
  };
}

async function mountHook(driver, pollMs) {
  const hook = { current: null };
  function Probe() {
    hook.current = useSetup(driver, pollMs);
    return null;
  }
  let renderer;
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(Probe));
  });
  mounted.add(renderer);
  return { hook, renderer: tracked(renderer) };
}

async function mountScreen(driver, pollMs) {
  let renderer;
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(SetupScreen, { driver, pollMs }));
  });
  mounted.add(renderer);
  return tracked(renderer);
}

/** A test may unmount early; afterEach then skips it. */
function tracked(renderer) {
  const unmount = renderer.unmount.bind(renderer);
  renderer.unmount = () => {
    mounted.delete(renderer);
    unmount();
  };
  return renderer;
}

/** Visible buttons as { label, disabled, click }. */
function buttons(renderer) {
  return renderer.root
    .findAll((node) => node.type === "button")
    .map((node) => ({
      label: textOf(node),
      disabled: node.props.disabled === true,
      click: () => act(async () => node.props.onClick?.({ preventDefault() {}, stopPropagation() {} })),
    }));
}

function button(renderer, label) {
  const found = buttons(renderer).find((b) => b.label === label);
  assert.ok(found, `no "${label}" button; have ${JSON.stringify(buttons(renderer).map((b) => b.label))}`);
  return found;
}

function textOf(node) {
  if (typeof node === "string") return node;
  return (node.children ?? []).map(textOf).join("");
}

const screenText = (renderer) => textOf(renderer.root);

describe("useSetup", () => {
  it("starts empty, then shows the parsed initial status", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    assert.equal(hook.current.status, null);
    await act(async () => shell.statusCalls[0].resolve({ phase: "choose", hostedAvailable: true, path: "/x" }));
    assert.deepEqual(hook.current.status, { phase: "choose", hostedAvailable: true });
  });

  it("lets a pushed status win over a late initial answer", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    await act(async () => shell.push({ phase: "verifying", step: "runtime" }));
    await act(async () => shell.statusCalls[0].resolve({ phase: "choose", hostedAvailable: true }));
    assert.deepEqual(hook.current.status, { phase: "verifying", step: "runtime" });
  });

  it("applies only the most recently issued status query when polls overlap", async () => {
    const shell = manualDriver({ events: false });
    mock.timers.enable({ apis: ["setInterval"] });
    try {
      const { hook } = await mountHook(shell.driver, 10);
      // The initial query is still in flight when the first tick issues a
      // second one; both start at the same sequence.
      mock.timers.tick(10);
      assert.equal(shell.statusCalls.length, 2);
      await act(async () => shell.statusCalls[0].resolve({ phase: "choose", hostedAvailable: false }));
      assert.equal(hook.current.status, null, "the older, superseded query is dropped");
      // The fresher answer settles second and must be the one that lands.
      await act(async () => shell.statusCalls[1].resolve({ phase: "ready", mode: "local" }));
      assert.deepEqual(hook.current.status, { phase: "ready", mode: "local" });
    } finally {
      mock.timers.reset();
    }
  });

  it("never applies an older poll answer once a newer query is in flight", async () => {
    const shell = manualDriver({ events: false });
    mock.timers.enable({ apis: ["setInterval"] });
    try {
      const { hook } = await mountHook(shell.driver, 10);
      mock.timers.tick(10);
      assert.equal(shell.statusCalls.length, 2);
      // The newest query stays unresolved. The older answer must not land,
      // even though it is the only answer that has settled.
      await act(async () => shell.statusCalls[0].resolve({ phase: "choose", hostedAvailable: false }));
      assert.equal(hook.current.status, null);
      mock.timers.tick(10);
      assert.equal(shell.statusCalls.length, 3);
      // A middle answer superseded by the third query is dropped too.
      await act(async () => shell.statusCalls[1].resolve({ phase: "verifying", step: "runtime" }));
      assert.equal(hook.current.status, null);
    } finally {
      mock.timers.reset();
    }
  });

  it("fails closed on a malformed push and on a refused status query", async () => {
    const pushed = manualDriver();
    const a = await mountHook(pushed.driver);
    await act(async () => pushed.push({ phase: "choose", hostedAvailable: "yes", token: "t" }));
    assert.deepEqual(a.hook.current.status, UNKNOWN_FAILURE);
    await act(async () => pushed.push("not a status"));
    assert.deepEqual(a.hook.current.status, UNKNOWN_FAILURE);

    const refused = manualDriver();
    const b = await mountHook(refused.driver);
    await act(async () => refused.statusCalls[0].reject(new Error("no shell")));
    assert.deepEqual(b.hook.current.status, UNKNOWN_FAILURE);
  });

  it("sends one action at a time and clears it when the shell reports back", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: true }));

    let accepted;
    await act(async () => {
      accepted = hook.current.act("local");
    });
    assert.equal(accepted, true);
    assert.equal(hook.current.pending, "local");

    await act(async () => {
      accepted = hook.current.act("hosted");
    });
    assert.equal(accepted, false, "a second choice while one is pending is refused");
    assert.deepEqual(shell.sentActions(), ["local"]);

    await act(async () => shell.push({ phase: "verifying", step: "runtime" }));
    assert.equal(hook.current.pending, null);
  });

  it("an identical duplicate status does not unlock a second action", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: true }));
    await act(async () => hook.current.act("local"));
    assert.equal(hook.current.pending, "local");

    // Same status by value, different object: no change happened at all.
    await act(async () => shell.push({ phase: "choose", hostedAvailable: true }));
    assert.equal(hook.current.pending, "local", "the duplicate does not answer the pending action");
    let accepted;
    await act(async () => {
      accepted = hook.current.act("hosted");
    });
    assert.equal(accepted, false, "only one non-Quit action at a time");
    assert.deepEqual(shell.sentActions(), ["local"]);
  });

  it("shows the generic failure when a refusal follows an identical duplicate", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: false }));
    await act(async () => hook.current.act("local"));
    await act(async () => shell.push({ phase: "choose", hostedAvailable: false }));
    await act(async () => shell.sends[0].reject(new Error("refused")));
    assert.equal(hook.current.pending, null);
    assert.deepEqual(hook.current.status, UNKNOWN_FAILURE, "nothing newer arrived, so the refusal shows");
  });

  it("allows Quit while another action is pending, and before any status", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    let accepted;
    await act(async () => {
      accepted = hook.current.act("quit");
    });
    assert.equal(accepted, true, "Quit before the first status");

    const busy = manualDriver();
    const b = await mountHook(busy.driver);
    await act(async () => busy.push({ phase: "choose", hostedAvailable: false }));
    await act(async () => b.hook.current.act("local"));
    await act(async () => {
      accepted = b.hook.current.act("quit");
    });
    assert.equal(accepted, true, "Quit while Local is pending");
    assert.deepEqual(busy.sentActions(), ["local", "quit"]);
    assert.equal(b.hook.current.pending, "quit");

    // Once Quit is sent, a status update does not make anything clickable again.
    await act(async () => busy.push({ phase: "verifying", step: "runtime" }));
    assert.equal(b.hook.current.pending, "quit");
    await act(async () => {
      accepted = b.hook.current.act("quit");
    });
    assert.equal(accepted, false, "Quit is sent once");
  });

  it("never sends Hosted unless the current screen offers it", async () => {
    const cases = [
      null,
      { phase: "choose", hostedAvailable: false },
      { phase: "verifying", step: "handshake" },
      { phase: "failed", reason: "bundle-broken", retryable: true },
      { phase: "failed", reason: "guard-failed", retryable: false },
      { phase: "ready", mode: "local" },
    ];
    for (const status of cases) {
      const shell = manualDriver();
      const { hook } = await mountHook(shell.driver);
      if (status) await act(async () => shell.push(status));
      let accepted;
      await act(async () => {
        accepted = hook.current.act("hosted");
      });
      assert.equal(accepted, false, JSON.stringify(status));
      assert.deepEqual(shell.sentActions(), [], JSON.stringify(status));
    }
  });

  it("shows the generic failure when an action is refused and nothing newer arrived", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: true }));
    await act(async () => hook.current.act("hosted"));
    await act(async () => shell.sends[0].reject(new Error("refused")));
    assert.equal(hook.current.pending, null);
    assert.deepEqual(hook.current.status, UNKNOWN_FAILURE);
  });

  it("keeps a newer status when a refusal arrives late", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: false }));
    await act(async () => hook.current.act("local"));
    await act(async () => shell.push({ phase: "verifying", step: "runtime" }));
    await act(async () => shell.sends[0].reject(new Error("late")));
    assert.deepEqual(hook.current.status, { phase: "verifying", step: "runtime" });
  });

  it("a refusal invalidates an in-flight query even when the failure is unchanged", async () => {
    const shell = manualDriver({ events: false });
    const { hook } = await mountHook(shell.driver, 5);
    await act(async () => shell.statusCalls[0].resolve("garbage"));
    assert.deepEqual(hook.current.status, UNKNOWN_FAILURE);
    await act(async () => hook.current.act("retry"));
    // The interval issues another query while the retry is still pending.
    await wait(12);
    assert.ok(shell.statusCalls.length > 1, "a query is in flight when the refusal lands");
    await act(async () => shell.sends[0].reject(new Error("refused")));
    assert.deepEqual(hook.current.status, UNKNOWN_FAILURE);
    await act(async () => shell.statusCalls.at(-1).resolve({ phase: "ready", mode: "local" }));
    assert.deepEqual(hook.current.status, UNKNOWN_FAILURE, "the older query is stale");
  });

  it("a sync throw from send goes through the same refusal path", async () => {
    const shell = manualDriver();
    shell.driver.send = () => {
      throw new Error("sync refusal");
    };
    const { hook } = await mountHook(shell.driver);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: false }));
    let accepted;
    await act(async () => {
      accepted = hook.current.act("local");
    });
    await wait(0);
    assert.equal(accepted, true);
    assert.equal(hook.current.pending, null);
    assert.deepEqual(hook.current.status, UNKNOWN_FAILURE);
  });

  it("ignores a refused send after unmount", async () => {
    const shell = manualDriver();
    observedSetters.length = 0;
    observeSetters.on = true;
    const { hook, renderer } = await mountHook(shell.driver);
    observeSetters.on = false;
    assert.equal(observedSetters.length, 2);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: false }));
    await act(async () => hook.current.act("local"));
    await act(async () => renderer.unmount());
    const before = observedSetters.map((setter) => setter.calls);
    await act(async () => shell.sends[0].reject(new Error("late")));
    await wait(0);
    assert.deepEqual(observedSetters.map((setter) => setter.calls), before, "no state update after unmount");
  });

  it("rejecting an earlier send keeps the later Quit lock, then rejecting Quit frees it", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: false }));
    await act(async () => hook.current.act("local"));
    await act(async () => hook.current.act("quit"));
    assert.deepEqual(shell.sentActions(), ["local", "quit"]);

    await act(async () => shell.sends[0].reject(new Error("local refused after Quit")));
    assert.equal(hook.current.pending, "quit");
    assert.deepEqual(hook.current.status, { phase: "choose", hostedAvailable: false });

    await act(async () => shell.sends[1].reject(new Error("quit refused")));
    assert.equal(hook.current.pending, null);
    assert.deepEqual(hook.current.status, UNKNOWN_FAILURE);
    let accepted;
    await act(async () => {
      accepted = hook.current.act("quit");
    });
    assert.equal(accepted, true, "Quit can be sent again");
    assert.deepEqual(shell.sentActions(), ["local", "quit", "quit"]);
  });

  it("keeps a newer status and re-enables Quit when a pending Quit is refused", async () => {
    const shell = manualDriver();
    const { hook } = await mountHook(shell.driver);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: false }));
    await act(async () => hook.current.act("quit"));
    await act(async () => shell.push({ phase: "verifying", step: "runtime" }));
    await act(async () => shell.sends[0].reject(new Error("refused")));
    assert.deepEqual(hook.current.status, { phase: "verifying", step: "runtime" });
    assert.equal(hook.current.pending, null);
    let accepted;
    await act(async () => {
      accepted = hook.current.act("quit");
    });
    assert.equal(accepted, true);
  });

  it("polls the status when the shell has no push channel, and stops at ready", async () => {
    const shell = manualDriver({ events: false });
    const { hook, renderer } = await mountHook(shell.driver, 5);
    assert.equal(shell.listenerCount(), 0);
    await act(async () => shell.statusCalls[0].resolve({ phase: "verifying", step: "runtime" }));
    await wait(20);
    assert.ok(shell.statusCalls.length > 1, "polled again");
    await act(async () => shell.statusCalls.at(-1).resolve({ phase: "ready", mode: "local" }));
    assert.deepEqual(hook.current.status, { phase: "ready", mode: "local" });
    const settled = shell.statusCalls.length;
    await wait(20);
    assert.equal(shell.statusCalls.length, settled, "no polling after ready");
    await act(async () => renderer.unmount());
  });

  it("stops listening when unmounted", async () => {
    const shell = manualDriver();
    const { renderer } = await mountHook(shell.driver);
    assert.equal(shell.listenerCount(), 1);
    await act(async () => renderer.unmount());
    assert.equal(shell.listenerCount(), 0);
  });
});

describe("SetupScreen", () => {
  it("shows Quit, enabled, before the shell first answers", async () => {
    const shell = manualDriver();
    const screen = await mountScreen(shell.driver);
    assert.deepEqual(
      buttons(screen).map(({ label, disabled }) => ({ label, disabled })),
      [{ label: "Quit", disabled: false }],
    );
    await act(async () => screen.unmount());
  });

  it("keeps Quit enabled while a choice is pending, and disables the rest", async () => {
    const shell = manualDriver();
    const screen = await mountScreen(shell.driver);
    await act(async () => shell.push({ phase: "choose", hostedAvailable: true }));
    await button(screen, "Run on this computer").click();
    assert.equal(button(screen, "Run on this computer").disabled, true);
    assert.equal(button(screen, "Use Kelp's servers this time").disabled, true);
    assert.equal(button(screen, "Quit").disabled, false);

    await button(screen, "Quit").click();
    assert.deepEqual(shell.sentActions(), ["local", "quit"]);
    assert.equal(button(screen, "Quit").disabled, true);
    await act(async () => screen.unmount());
  });

  it("renders no Hosted button on any failure", async () => {
    for (const reason of ["bundle-missing", "bundle-broken", "handshake-failed", "guard-failed", "unknown"]) {
      for (const retryable of [true, false]) {
        const shell = manualDriver();
        const screen = await mountScreen(shell.driver);
        await act(async () => shell.push({ phase: "failed", reason, retryable }));
        const labels = buttons(screen).map((b) => b.label);
        assert.deepEqual(labels, retryable ? ["Try again", "Quit"] : ["Quit"], `${reason}/${retryable}`);
        await act(async () => screen.unmount());
      }
    }
  });

  it("never renders text the shell sent outside the contract", async () => {
    const shell = manualDriver();
    const screen = await mountScreen(shell.driver);
    await act(async () =>
      shell.push({
        phase: "failed",
        reason: "bundle-broken",
        retryable: true,
        message: "Traceback /opt/kelp/python3",
        token: "secret-token",
      }),
    );
    const text = screenText(screen);
    assert.doesNotMatch(text, /Traceback|python3|secret-token/);
    assert.match(text, /Kelp could not start/);
    await act(async () => screen.unmount());
  });
});

describe("fake driver scenarios", () => {
  const STEP = 2;

  async function run(scenario, options = {}) {
    const driver = fakeSetupDriver(scenario, { stepMs: STEP, ...options });
    const screen = await mountScreen(driver, STEP);
    return { driver, screen };
  }

  it("covers every scenario it advertises", () => {
    assert.deepEqual([...FAKE_SCENARIOS].sort(), [
      "broken",
      "first-run",
      "garbage",
      "guard",
      "local-only",
      "missing",
      "stuck",
    ]);
  });

  it("first-run: offers Hosted, then Local verifies to ready", async () => {
    const { driver, screen } = await run("first-run");
    assert.ok(buttons(screen).some((b) => b.label === "Use Kelp's servers this time"));
    await button(screen, "Run on this computer").click();
    await wait(STEP * 6);
    assert.match(screenText(screen), /Kelp will run on this computer from now on/);
    assert.deepEqual(driver.sent, ["local"]);
    await act(async () => screen.unmount());
  });

  it("first-run: Hosted is one launch only", async () => {
    const { screen } = await run("first-run");
    await button(screen, "Use Kelp's servers this time").click();
    await wait(STEP * 4);
    assert.match(screenText(screen), /for this launch only/);
    await act(async () => screen.unmount());
  });

  it("local-only: no Hosted option", async () => {
    const { screen } = await run("local-only");
    assert.deepEqual(buttons(screen).map((b) => b.label), ["Run on this computer", "Quit"]);
    await act(async () => screen.unmount());
  });

  for (const [scenario, copy] of [
    ["broken", /did not respond as expected/],
    ["guard", /could not confirm it was private/],
  ]) {
    it(`${scenario}: fails with Try again and Quit only, and Retry recovers`, async () => {
      const { driver, screen } = await run(scenario);
      await wait(STEP * 6);
      assert.match(screenText(screen), copy);
      assert.deepEqual(buttons(screen).map((b) => b.label), ["Try again", "Quit"]);
      await button(screen, "Try again").click();
      await wait(STEP * 6);
      assert.match(screenText(screen), /Kelp is ready/);
      assert.deepEqual(driver.sent, ["retry"]);
      await act(async () => screen.unmount());
    });
  }

  it("missing: Quit only", async () => {
    const { screen } = await run("missing");
    assert.match(screenText(screen), /missing the part that runs on your computer/);
    assert.deepEqual(buttons(screen).map((b) => b.label), ["Quit"]);
    await act(async () => screen.unmount());
  });

  it("garbage: fails closed and renders nothing it was sent", async () => {
    const { screen } = await run("garbage");
    const text = screenText(screen);
    assert.match(text, /Kelp could not finish setting up/);
    assert.doesNotMatch(text, /python3|do-not-render/);
    assert.deepEqual(buttons(screen).map((b) => b.label), ["Try again", "Quit"]);
    await act(async () => screen.unmount());
  });

  it("stuck: Quit still works while the choice never answers", async () => {
    let quit = 0;
    const { driver, screen } = await run("stuck", { onQuit: () => (quit += 1) });
    await button(screen, "Run on this computer").click();
    await wait(STEP * 6);
    assert.equal(button(screen, "Quit").disabled, false);
    await button(screen, "Quit").click();
    assert.equal(quit, 1);
    assert.deepEqual(driver.sent, ["local", "quit"]);
    await act(async () => screen.unmount());
  });

  it("without events: the page polls its way to ready", async () => {
    const { driver, screen } = await run("first-run", { events: false });
    assert.equal(driver.subscribe, undefined);
    await button(screen, "Run on this computer").click();
    await wait(STEP * 12);
    assert.match(screenText(screen), /Kelp is ready/);
    await act(async () => screen.unmount());
  });
});
