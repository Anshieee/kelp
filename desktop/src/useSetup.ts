// Setup status tracking, kept out of the .tsx so node --test can load it.
//
// Recovery rules enforced here, on top of what setup.ts decides to show:
// - every status from the shell goes through parseSetupStatus, so anything
//   malformed becomes the generic failure (fail-closed);
// - an action is sent only if the current screen offers it, so a stale click
//   or a scripted call cannot send Hosted from a failure;
// - one non-Quit action at a time, but Quit is always allowed, even while
//   another action is pending or before the first status arrives;
// - a refused action shows the generic failure, unless the shell has already
//   reported something newer.

import { useCallback, useEffect, useRef, useState } from "react";

import {
  UNKNOWN_FAILURE,
  parseSetupStatus,
  setupView,
  type SetupAction,
  type SetupStatus,
} from "./setup";
import type { SetupDriver } from "./setupDriver";

/** How often to ask for the status when the shell has no push event. */
export const POLL_MS = 500;

export interface SetupState {
  /** `null` until the shell first answers. */
  status: SetupStatus | null;
  /** The action awaiting the shell, if any. */
  pending: SetupAction | null;
  /** Send an action. Returns false when the current screen does not offer it. */
  act: (action: SetupAction) => boolean;
}

export function useSetup(driver: SetupDriver, pollMs: number = POLL_MS): SetupState {
  const [status, setStatus] = useState<SetupStatus | null>(null);
  const [pending, setPending] = useState<SetupAction | null>(null);

  // Read inside callbacks without re-subscribing on every change.
  const statusRef = useRef<SetupStatus | null>(null);
  const pendingRef = useRef<SetupAction | null>(null);
  // Bumped on every status applied, so a late answer or a late refusal can
  // tell whether something newer already arrived.
  const seq = useRef(0);

  const apply = useCallback((next: SetupStatus) => {
    seq.current += 1;
    statusRef.current = next;
    setStatus(next);
    // A new status answers any pending action, except Quit: once the user
    // has asked to quit, nothing else becomes clickable again.
    if (pendingRef.current !== "quit") {
      pendingRef.current = null;
      setPending(null);
    }
  }, []);

  useEffect(() => {
    let disposed = false;

    // Each query remembers the sequence it started at, and is dropped if a
    // newer status (pushed, or from a later query) has landed since.
    const query = () => {
      const startedAt = seq.current;
      driver.status().then(
        (value) => {
          if (!disposed && seq.current === startedAt) apply(parseSetupStatus(value));
        },
        () => {
          if (!disposed && seq.current === startedAt) apply(UNKNOWN_FAILURE);
        },
      );
    };

    const unsubscribe = driver.subscribe?.((value) => {
      if (!disposed) apply(parseSetupStatus(value));
    });
    query();

    // No push channel: keep asking until the shell reports ready.
    const timer = driver.subscribe
      ? undefined
      : setInterval(() => {
          if (statusRef.current?.phase !== "ready") query();
        }, pollMs);

    return () => {
      disposed = true;
      unsubscribe?.();
      if (timer !== undefined) clearInterval(timer);
    };
  }, [driver, apply, pollMs]);

  const act = useCallback(
    (action: SetupAction) => {
      if (action !== "quit") {
        if (pendingRef.current !== null) return false;
        const offered = setupView(statusRef.current).actions.some((a) => a.action === action);
        if (!offered) return false;
      } else if (pendingRef.current === "quit") {
        return false;
      }

      pendingRef.current = action;
      setPending(action);
      const sentAt = seq.current;
      driver.send(action).catch(() => {
        if (pendingRef.current !== action) return;
        if (seq.current === sentAt) {
          // The shell refused and said nothing since: show the failure.
          pendingRef.current = null;
          setPending(null);
          apply(UNKNOWN_FAILURE);
        } else {
          pendingRef.current = null;
          setPending(null);
        }
      });
      return true;
    },
    [driver, apply],
  );

  return { status, pending, act };
}
