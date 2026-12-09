// First-run setup and recovery (#83): the status contract and what each
// status may offer, pinned directly against src/setup.ts. How the status
// reaches the screen is in setup_screen.test.mjs; the shell adapter is in
// setup_driver.test.mjs.

import { describe, it } from "node:test";
import assert from "node:assert/strict";

import { SETUP_STEPS, UNKNOWN_FAILURE, parseSetupStatus, setupView } from "../src/setup.ts";

const actions = (status) => setupView(status).actions.map((a) => a.action);

describe("parseSetupStatus", () => {
  it("accepts each phase the contract defines", () => {
    assert.deepEqual(parseSetupStatus({ phase: "choose", hostedAvailable: true }), { phase: "choose", hostedAvailable: true });
    for (const step of SETUP_STEPS) {
      assert.deepEqual(parseSetupStatus({ phase: "verifying", step }), { phase: "verifying", step });
    }
    assert.deepEqual(
      parseSetupStatus({ phase: "failed", reason: "guard-failed", retryable: false }),
      { phase: "failed", reason: "guard-failed", retryable: false },
    );
    assert.deepEqual(
      parseSetupStatus({ phase: "failed", reason: "handshake-failed", retryable: true }),
      { phase: "failed", reason: "handshake-failed", retryable: true },
    );
    assert.deepEqual(parseSetupStatus({ phase: "ready", mode: "local" }), { phase: "ready", mode: "local" });
    assert.deepEqual(parseSetupStatus({ phase: "ready", mode: "hosted" }), { phase: "ready", mode: "hosted" });
  });

  it("turns anything malformed into a failure, never a choice", () => {
    for (const value of [
      undefined,
      null,
      "choose",
      42,
      {},
      { phase: "choose!" },
      { phase: "verifying", step: "install" },
      { phase: "ready", mode: "remote" },
      { phase: "ready" },
    ]) {
      assert.deepEqual(parseSetupStatus(value), UNKNOWN_FAILURE, JSON.stringify(value));
    }
  });

  it("fails closed unless hostedAvailable is a real boolean", () => {
    assert.deepEqual(parseSetupStatus({ phase: "choose", hostedAvailable: true }), { phase: "choose", hostedAvailable: true });
    assert.deepEqual(parseSetupStatus({ phase: "choose", hostedAvailable: false }), { phase: "choose", hostedAvailable: false });
    for (const hostedAvailable of [undefined, "true", "false", 1, 0, null, {}]) {
      assert.deepEqual(
        parseSetupStatus({ phase: "choose", hostedAvailable }),
        UNKNOWN_FAILURE,
        JSON.stringify(hostedAvailable),
      );
    }
  });

  it("fails closed unless retryable is a real boolean", () => {
    for (const retryable of [undefined, "false", "true", 1, 0, null, {}]) {
      assert.deepEqual(
        parseSetupStatus({ phase: "failed", reason: "bundle-broken", retryable }),
        UNKNOWN_FAILURE,
        JSON.stringify(retryable),
      );
    }
  });

  it("drops every field the contract does not define", () => {
    const parsed = parseSetupStatus({
      phase: "failed",
      reason: "bundle-broken",
      retryable: true,
      message: "Traceback: /opt/kelp/python3 failed",
      path: "/opt/kelp/python3",
      bearer: "secret",
      port: 51234,
    });
    assert.deepEqual(Object.keys(parsed).sort(), ["phase", "reason", "retryable"]);
  });

  it("maps an unknown failure reason to the generic one", () => {
    assert.deepEqual(parseSetupStatus({ phase: "failed", reason: "ENOENT", retryable: false }), {
      phase: "failed",
      reason: "unknown",
      retryable: false,
    });
  });
});

describe("setupView", () => {
  it("offers Run on this computer and Quit on first run, Hosted only when available", () => {
    assert.deepEqual(actions({ phase: "choose", hostedAvailable: true }), ["local", "hosted", "quit"]);
    assert.deepEqual(actions({ phase: "choose", hostedAvailable: false }), ["local", "quit"]);
  });

  it("words Hosted as this launch only", () => {
    const hosted = setupView({ phase: "choose", hostedAvailable: true }).actions.find((a) => a.action === "hosted");
    assert.match(hosted.label, /this time/);
    assert.match(setupView({ phase: "ready", mode: "hosted" }).body, /this launch only/);
  });

  it("never offers Hosted from a failure", () => {
    for (const reason of ["bundle-missing", "bundle-broken", "handshake-failed", "guard-failed", "unknown"]) {
      for (const retryable of [true, false]) {
        const offered = actions({ phase: "failed", reason, retryable });
        assert.ok(!offered.includes("hosted"), `${reason}/${retryable}`);
        assert.ok(!offered.includes("local"), `${reason}/${retryable}`);
        assert.deepEqual(offered, retryable ? ["retry", "quit"] : ["quit"]);
      }
    }
  });

  it("gives every failure fixed copy with no paths, commands, or keys", () => {
    for (const reason of ["bundle-missing", "bundle-broken", "handshake-failed", "guard-failed", "unknown"]) {
      const { body } = setupView({ phase: "failed", reason, retryable: true });
      assert.ok(body.length > 0);
      assert.doesNotMatch(body, /[/\\$`]|python|sudo|pip|api key|token|port/i, reason);
    }
  });

  it("marks steps done, active, and pending in order", () => {
    const { steps, actions: offered } = setupView({ phase: "verifying", step: "handshake" });
    assert.deepEqual(steps.map((s) => s.state), ["done", "active", "pending"]);
    assert.deepEqual(offered.map((a) => a.action), ["quit"]);
  });

  it("offers nothing once ready", () => {
    assert.deepEqual(actions({ phase: "ready", mode: "local" }), []);
  });

  it("offers only Quit before the first status arrives", () => {
    assert.deepEqual(actions(null), ["quit"]);
  });

  it("offers Quit on every screen still waiting on the user or the shell", () => {
    const waiting = [
      null,
      { phase: "choose", hostedAvailable: true },
      { phase: "choose", hostedAvailable: false },
      ...SETUP_STEPS.map((step) => ({ phase: "verifying", step })),
      { phase: "failed", reason: "unknown", retryable: true },
      { phase: "failed", reason: "bundle-missing", retryable: false },
    ];
    for (const status of waiting) assert.ok(actions(status).includes("quit"), JSON.stringify(status));
  });
});
