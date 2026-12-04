// The setup adapter (#83): the screen and hook only see a SetupDriver, and
// every shell name lives in a SetupBinding. These tests drive the adapter
// with a recording transport, so no Tauri shell is needed, and check that a
// different binding (renamed commands, no event) needs no other change.

import { register } from "node:module";
import { describe, it } from "node:test";
import assert from "node:assert/strict";

register(new URL("./helpers/tsx_loader.mjs", import.meta.url));

const { PROPOSED_BINDING, createSetupDriver } = await import("../src/setupDriver.ts");

function recordingTransport({ withEvents = true, reply = { phase: "choose", hostedAvailable: false } } = {}) {
  const invoked = [];
  const listeners = new Map();
  let unlistened = 0;
  const transport = {
    async invoke(command, args) {
      invoked.push(args === undefined ? [command] : [command, args]);
      return reply;
    },
  };
  if (withEvents) {
    transport.listen = async (event, handler) => {
      listeners.set(event, handler);
      return () => {
        unlistened += 1;
        listeners.delete(event);
      };
    };
  }
  return {
    transport,
    invoked,
    emit: (event, payload) => listeners.get(event)?.(payload),
    listening: (event) => listeners.has(event),
    get unlistened() {
      return unlistened;
    },
  };
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

describe("createSetupDriver", () => {
  it("maps each action to the binding's command and arguments", async () => {
    const shell = recordingTransport();
    const driver = createSetupDriver(shell.transport, PROPOSED_BINDING);
    for (const action of ["local", "hosted", "retry", "quit"]) await driver.send(action);
    assert.deepEqual(shell.invoked, [
      ["setup_choose", { mode: "local" }],
      ["setup_choose", { mode: "hosted" }],
      ["setup_retry"],
      ["setup_quit"],
    ]);
  });

  it("asks for the status with the binding's command and passes the payload through unparsed", async () => {
    const raw = { phase: "choose", hostedAvailable: true, extra: "kept for the parser to drop" };
    const shell = recordingTransport({ reply: raw });
    const driver = createSetupDriver(shell.transport, PROPOSED_BINDING);
    assert.equal(await driver.status(), raw);
    assert.deepEqual(shell.invoked, [["setup_status"]]);
  });

  it("follows a renamed binding with no other change", async () => {
    const shell = recordingTransport();
    const driver = createSetupDriver(shell.transport, {
      statusCommand: "kelp_setup_state",
      actions: {
        local: { command: "kelp_setup_local" },
        hosted: { command: "kelp_setup_hosted_once" },
        retry: { command: "kelp_setup_retry" },
        quit: { command: "kelp_exit" },
      },
      statusEvent: "kelp://setup",
    });
    await driver.status();
    await driver.send("hosted");
    await driver.send("quit");
    assert.deepEqual(shell.invoked, [["kelp_setup_state"], ["kelp_setup_hosted_once"], ["kelp_exit"]]);

    const seen = [];
    const stop = driver.subscribe((status) => seen.push(status));
    await tick();
    assert.ok(shell.listening("kelp://setup"));
    assert.ok(!shell.listening("setup-status"));
    shell.emit("kelp://setup", { phase: "ready", mode: "local" });
    assert.deepEqual(seen, [{ phase: "ready", mode: "local" }]);
    stop();
  });

  it("offers no push channel when the binding has no event, so the page polls", () => {
    const shell = recordingTransport();
    const { statusEvent: _dropped, ...noEvent } = PROPOSED_BINDING;
    assert.equal(createSetupDriver(shell.transport, noEvent).subscribe, undefined);
  });

  it("offers no push channel when the transport cannot listen", () => {
    const shell = recordingTransport({ withEvents: false });
    assert.equal(createSetupDriver(shell.transport, PROPOSED_BINDING).subscribe, undefined);
  });

  it("unbinds a listener that finishes binding after unsubscribe", async () => {
    const shell = recordingTransport();
    const driver = createSetupDriver(shell.transport, PROPOSED_BINDING);
    const seen = [];
    const stop = driver.subscribe((status) => seen.push(status));
    stop();
    await tick();
    assert.equal(shell.unlistened, 1);
    shell.emit("setup-status", { phase: "ready", mode: "local" });
    assert.deepEqual(seen, []);
  });

  it("survives a listener that fails to bind", async () => {
    const driver = createSetupDriver(
      {
        invoke: async () => null,
        listen: async () => {
          throw new Error("no event system");
        },
      },
      PROPOSED_BINDING,
    );
    const stop = driver.subscribe(() => {});
    await tick();
    stop();
  });
});
