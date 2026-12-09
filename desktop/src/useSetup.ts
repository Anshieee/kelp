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

/** Structural equality: a duplicate poll is not a status change. */
function sameStatus(current: SetupStatus | null, next: SetupStatus): boolean {
  if (current === null) return false;
  switch (current.phase) {
    case "choose":
      return next.phase === "choose" && current.hostedAvailable === next.hostedAvailable;
    case "verifying":
      return next.phase === "verifying" && current.step === next.step;
    case "failed":
      return (
        next.phase === "failed" && current.reason === next.reason && current.retryable === next.retryable
      );
    case "ready":
      return next.phase === "ready" && current.mode === next.mode;
  }
  // A new status variant must be handled above, not silently treated as a change.
  const unreachable: never = current;
  return unreachable;
}

export function useSetup(driver: SetupDriver, pollMs: number = POLL_MS): SetupState {
  const [status, setStatus] = useState<SetupStatus | null>(null);
  const [pending, setPending] = useState<SetupAction | null>(null);

  // Read inside callbacks without re-subscribing on every change.
  const statusRef = useRef<SetupStatus | null>(null);
  const pendingRef = useRef<SetupAction | null>(null);
  // Bumped on every real status change, so a late answer or a late refusal can
  // tell whether something newer already arrived.
  const seq = useRef(0);
  // A refusal must never update a screen that has gone away.
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const apply = useCallback((next: SetupStatus) => {
    if (sameStatus(statusRef.current, next)) return;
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

  // Deliberate failure application (a refused action with nothing newer)
  // invalidates older queries even when the screen already shows that exact
  // failure, which `apply` would treat as a no-op.
  const fail = useCallback(() => {
    seq.current += 1;
    statusRef.current = UNKNOWN_FAILURE;
    setStatus(UNKNOWN_FAILURE);
    pendingRef.current = null;
    setPending(null);
  }, []);

  useEffect(() => {
    let disposed = false;
    // Only the most recently issued query may apply. Two overlapping polls
    // start at the same sequence, otherwise the first to settle could bump
    // seq and make the fresher answer look stale.
    let latestQuery = 0;

    const query = () => {
      const issued = ++latestQuery;
      const startedAt = seq.current;
      driver.status().then(
        (value) => {
          if (!disposed && issued === latestQuery && seq.current === startedAt) apply(parseSetupStatus(value));
        },
        () => {
          if (!disposed && issued === latestQuery && seq.current === startedAt) apply(UNKNOWN_FAILURE);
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
      // Both a rejected promise and a synchronous throw take the same path.
      let sent: Promise<void>;
      try {
        sent = driver.send(action);
      } catch {
        sent = Promise.reject<void>();
      }
      void Promise.resolve(sent).catch(() => {
        if (!mounted.current || pendingRef.current !== action) return;
        pendingRef.current = null;
        setPending(null);
        if (seq.current === sentAt) {
          // The shell refused and said nothing since: show the failure and
          // invalidate any query issued before it.
          fail();
        }
      });
      return true;
    },
    [driver, fail],
  );

  return { status, pending, act };
}
