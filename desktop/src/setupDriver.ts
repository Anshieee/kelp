// The setup window's only dependency on the shell.
//
// The screen and useSetup talk to a SetupDriver: ask for the status, send one
// of four actions, and optionally hear pushed updates. They never see a
// command name, an argument shape, or an event name. Those live in a
// SetupBinding, so the runtime wiring can settle on its own names (or drop
// the event and let the page poll) by changing one object here, not the
// screen.

import type { SetupAction } from "./setup";
import { isTauri } from "./tauri";

export interface SetupDriver {
  /** The current status, unparsed: payloads are untrusted until parseSetupStatus. */
  status(): Promise<unknown>;
  /** Ask the shell to act. The shell answers by changing the status. */
  send(action: SetupAction): Promise<void>;
  /**
   * Optional push channel. Without it, useSetup polls `status()`. Returns an
   * unsubscribe that must be safe to call before the listener has bound.
   */
  subscribe?(handler: (status: unknown) => void): () => void;
}

/** A shell transport: invoke a command, and (if it has events) listen to one. */
export interface ShellTransport {
  invoke(command: string, args?: Record<string, unknown>): Promise<unknown>;
  listen?(event: string, handler: (payload: unknown) => void): Promise<() => void>;
}

/** How the shell names the setup contract. */
export interface SetupBinding {
  statusCommand: string;
  actions: Record<SetupAction, { command: string; args?: Record<string, unknown> }>;
  /** Omit when the shell has no push event; the page then polls. */
  statusEvent?: string;
}

/**
 * The names proposed in #83. Provisional: the runtime wiring is tracked
 * separately and may rename these or drop the event. Only this object, not
 * the screen or the hook, should change when it does.
 */
export const PROPOSED_BINDING: SetupBinding = {
  statusCommand: "setup_status",
  actions: {
    local: { command: "setup_choose", args: { mode: "local" } },
    hosted: { command: "setup_choose", args: { mode: "hosted" } },
    retry: { command: "setup_retry" },
    quit: { command: "setup_quit" },
  },
  statusEvent: "setup-status",
};

/** Build a driver from any transport and binding. Pure, so tests need no shell. */
export function createSetupDriver(transport: ShellTransport, binding: SetupBinding): SetupDriver {
  const driver: SetupDriver = {
    status: () => transport.invoke(binding.statusCommand),
    send: async (action) => {
      const { command, args } = binding.actions[action];
      await transport.invoke(command, args);
    },
  };

  const { listen } = transport;
  const event = binding.statusEvent;
  if (listen && event) {
    driver.subscribe = (handler) => {
      let disposed = false;
      let unlisten: (() => void) | undefined;
      listen(event, (payload) => {
        if (!disposed) handler(payload);
      }).then(
        (stop) => {
          if (disposed) stop();
          else unlisten = stop;
        },
        // A listener that never binds is not fatal: the initial query still
        // answers, and a refused action still surfaces as a failure.
        () => {},
      );
      return () => {
        disposed = true;
        unlisten?.();
      };
    };
  }
  return driver;
}

/** The Tauri transport. Outside the shell every invoke rejects. */
export const tauriTransport: ShellTransport = {
  async invoke(command, args) {
    if (!isTauri()) throw new Error("setup is only available inside the Kelp app");
    const { invoke } = await import("@tauri-apps/api/core");
    return invoke<unknown>(command, args);
  },
  async listen(event, handler) {
    if (!isTauri()) return () => {};
    const { listen } = await import("@tauri-apps/api/event");
    return listen<unknown>(event, ({ payload }) => handler(payload));
  },
};
