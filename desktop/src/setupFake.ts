// Stand-in for the shell's setup state machine, so the screen can be reviewed
// in a browser and tested in Node with no Rust. setup.tsx loads it only when
// `import.meta.env.DEV` is set and there is no Tauri shell, so it is never on
// a release path.
//
// Scenarios (`?setup=` in the browser):
//   first-run (default)  choose with Hosted offered -> verify -> ready
//   local-only           choose without Hosted -> verify -> ready
//   broken               verify fails at the handshake; Retry then succeeds
//   guard                verify fails at the loopback guard; Retry then succeeds
//   missing              bundle missing, not retryable
//   garbage              the shell sends something malformed
//   stuck                a launch that never finishes, to try Quit mid-action
// Add `&events=0` to drop the push channel and make the page poll instead.

import type { SetupAction, SetupStatus, SetupStep } from "./setup";
import type { SetupDriver } from "./setupDriver";

export const FAKE_SCENARIOS = [
  "first-run",
  "local-only",
  "broken",
  "guard",
  "missing",
  "garbage",
  "stuck",
] as const;

export type FakeScenario = (typeof FAKE_SCENARIOS)[number];

export interface FakeOptions {
  /** Delay between verification steps. */
  stepMs?: number;
  /** Offer a push channel. Off means the page has to poll. */
  events?: boolean;
  /** Called when Quit is sent; a browser tab cannot close itself. */
  onQuit?: () => void;
}

export interface FakeSetupDriver extends SetupDriver {
  /** Every action the page sent, in order. */
  readonly sent: SetupAction[];
}

export function isFakeScenario(value: unknown): value is FakeScenario {
  return FAKE_SCENARIOS.includes(value as FakeScenario);
}

export function fakeSetupDriver(scenario: string | null, options: FakeOptions = {}): FakeSetupDriver {
  const name: FakeScenario = isFakeScenario(scenario) ? scenario : "first-run";
  const stepMs = options.stepMs ?? 900;

  const listeners = new Set<(status: unknown) => void>();
  const sent: SetupAction[] = [];
  let timers: ReturnType<typeof setTimeout>[] = [];
  let attempts = 0;
  let quit = false;

  let current: unknown =
    name === "missing"
      ? ({ phase: "failed", reason: "bundle-missing", retryable: false } satisfies SetupStatus)
      : name === "garbage"
        ? { phase: "choose!", path: "/opt/kelp/python3", token: "do-not-render" }
        : name === "broken" || name === "guard"
          ? ({ phase: "verifying", step: "runtime" } satisfies SetupStatus)
          : ({ phase: "choose", hostedAvailable: name === "first-run" } satisfies SetupStatus);

  const emit = (status: unknown) => {
    current = status;
    for (const listener of listeners) listener(status);
  };

  const clear = () => {
    for (const timer of timers) clearTimeout(timer);
    timers = [];
  };

  const later = (ms: number, fn: () => void) => {
    timers.push(setTimeout(fn, ms));
  };

  const run = (mode: "local" | "hosted") => {
    clear();
    attempts += 1;
    const failAt: SetupStep | null =
      attempts === 1 && name === "broken"
        ? "handshake"
        : attempts === 1 && name === "guard"
          ? "loopback-guard"
          : null;
    const steps: SetupStep[] = mode === "local" ? ["runtime", "handshake", "loopback-guard"] : ["runtime"];

    steps.forEach((step, index) => {
      later(index * stepMs, () => {
        if (step === failAt) {
          clear();
          emit({
            phase: "failed",
            reason: step === "handshake" ? "handshake-failed" : "guard-failed",
            retryable: true,
          } satisfies SetupStatus);
          return;
        }
        emit({ phase: "verifying", step } satisfies SetupStatus);
      });
    });
    if (!failAt && name !== "stuck") {
      later(steps.length * stepMs, () => emit({ phase: "ready", mode } satisfies SetupStatus));
    }
  };

  // The failing scenarios start mid-verification, as a remembered Local
  // launch would: no choice screen, straight into the checks.
  if (name === "broken" || name === "guard") run("local");

  const driver: FakeSetupDriver = {
    sent,
    status: async () => current,
    async send(action) {
      sent.push(action);
      if (quit) return;
      switch (action) {
        case "local":
        case "hosted":
          // "stuck" accepts the choice but never answers, so Quit can be
          // tried while an action is pending.
          if (name === "stuck") return new Promise<void>(() => {});
          run(action);
          return;
        case "retry":
          run("local");
          return;
        case "quit":
          quit = true;
          clear();
          options.onQuit?.();
          return;
      }
    },
  };

  if (options.events !== false) {
    driver.subscribe = (handler) => {
      listeners.add(handler);
      return () => listeners.delete(handler);
    };
  }
  return driver;
}
