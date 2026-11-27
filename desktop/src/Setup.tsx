// Kelp's Linux setup window — the only surface for first-run Local setup and
// startup recovery.
//
// The window is deliberately isolated: it owns its HTML entry (`setup.html`),
// talks to Rust through five no-argument commands, and never loads the chat
// bridge, the viewer, or the hosted API client. Rust is the only authority on
// state; this component renders whatever status arrives and dispatches one of
// the frozen actions. There is no path, key, model, or provider input here —
// only `setup_status`, `setup_choose_local`, `setup_retry`,
// `setup_use_hosted`, and `setup_quit`.
//
// Status handling is discriminated and fails closed. A rejection, a payload
// that is not one of the eight known strings, or a check that never settles is
// shown as an "unverified" recovery state with Retry and Quit — never Hosted,
// because Hosted requires a verified package and nothing was verified. The
// rejection itself is never rendered, so no raw IPC text, path, or transport
// detail can leak into the window.
//
// `starting` is the only status that is re-checked. Polling is a chained
// `setTimeout` (one read in flight at a time) plus an absolute wall-clock
// deadline, and it is cancelled on unmount or as soon as the status changes.
// The deadline is independent of tick counting and of any single invoke, so a
// read that never settles — or a mutation that keeps the window busy — cannot
// extend `starting` forever. A hidden window skips reads; it still expires.
//
// Concurrency is deliberately split by kind, because the backend's status read
// is cheap and never runs setup or takes the setup lock:
//
// - Mutating actions (`setup_choose_local`, `setup_retry`, `setup_use_hosted`)
//   are serialized here; the backend's serialization is authoritative.
// - `setup_quit` is never queued behind a read or a hung mutation, so the
//   escape hatch stays operable (the native window controls always remain).
// - A status read never *starts* while an action is pending, but a read that
//   was already in flight may overlap a later action. Each mutation bumps a
//   generation token; a read (or superseded mutation) that settles under an
//   older token is discarded instead of overwriting the newer result. That
//   overlap is expected, not a race the UI tries to serialize.
//
// Accessibility: native buttons (no focus is forced), one live region that is
// polite for progress and assertive for failures, and a heading the window
// landmarks point at. Actions are disabled while one is in flight — except
// Quit, which stays available unless Quit itself is in flight — and a ref
// guard makes a programmatic duplicate click a no-op.

import { useCallback, useEffect, useRef, useState } from "react";

import { isTauri } from "./tauri";

/**
 * The exact wire strings `setup_status` and the action commands may return.
 * Order mirrors the Rust contract but nothing here depends on it.
 */
export const SETUP_STATUSES = [
  "choose",
  "starting",
  "runtime_invalid",
  "state_invalid",
  "setup_busy",
  "model_access_unavailable",
  "start_failed",
  "save_failed",
] as const;

export type SetupStatus = (typeof SETUP_STATUSES)[number];

/** Accept only an exact known status; anything else is "unknown". */
export function parseSetupStatus(value: unknown): SetupStatus | null {
  return typeof value === "string" &&
    (SETUP_STATUSES as readonly string[]).includes(value)
    ? (value as SetupStatus)
    : null;
}

export type SetupAction = "choose_local" | "retry" | "use_hosted" | "quit";

const ACTION_COMMANDS: Record<SetupAction, string> = {
  choose_local: "setup_choose_local",
  retry: "setup_retry",
  use_hosted: "setup_use_hosted",
  quit: "setup_quit",
};

/**
 * What the window is showing. `unverified` is local UI state, not a wire
 * status: it means the webview could not get a trustworthy answer.
 */
export type SetupView =
  | { kind: "loading" }
  | { kind: "status"; status: SetupStatus }
  | { kind: "unverified"; reason: "transport" | "unexpected" | "timeout" };

export type SetupTone = "neutral" | "busy" | "error";

export interface SetupCopy {
  heading: string;
  detail: string;
  live: string;
  tone: SetupTone;
  note?: string;
}

const HOSTED_NOTE =
  "Hosted starts Kelp with the hosted service for this launch. It does not save a local setup.";
const HOSTED_FAILURE_NOTE =
  "Hosted for this launch does not save anything on this computer.";

/**
 * Path-free, key-free copy for every state. This is the only place the window
 * gets user-visible text, so a failure can never echo a Rust error, a state
 * file location, or a provider detail.
 */
export function setupCopy(view: SetupView): SetupCopy {
  if (view.kind === "loading") {
    return {
      heading: "Kelp",
      live: "Checking this computer's setup.",
      detail: "Kelp is checking whether a local runtime is ready.",
      tone: "neutral",
    };
  }

  if (view.kind === "unverified") {
    if (view.reason === "timeout") {
      return {
        heading: "Local runtime is still starting",
        live: "Kelp could not confirm the local runtime started.",
        detail:
          "The check timed out, so nothing was saved. Retry, or quit and start Kelp again later.",
        tone: "error",
      };
    }
    if (view.reason === "transport") {
      return {
        heading: "Setup could not be checked",
        live: "Kelp could not reach its setup service.",
        detail: "Nothing changed. Retry, or quit and start Kelp again later.",
        tone: "error",
      };
    }
    return {
      heading: "Setup could not be verified",
      live: "Kelp received an unrecognized setup response.",
      detail: "Nothing changed. Retry, or quit and start Kelp again later.",
      tone: "error",
    };
  }

  switch (view.status) {
    case "choose":
      return {
        heading: "Set up Kelp",
        live: "Kelp is ready to set up.",
        detail:
          "Run Kelp locally on this computer, or continue with Hosted. Local setup creates and starts Kelp's own runtime.",
        tone: "neutral",
        note: HOSTED_NOTE,
      };
    case "starting":
      return {
        heading: "Starting Kelp",
        live: "Starting the local runtime.",
        detail: "Kelp is starting its local runtime. This can take a moment.",
        tone: "busy",
      };
    case "runtime_invalid":
      return {
        heading: "Local setup is unavailable",
        live: "The bundled runtime did not pass its integrity check.",
        detail:
          "Local setup stays off and nothing is saved. Retry, or quit and start Kelp again later.",
        tone: "error",
      };
    case "state_invalid":
      return {
        heading: "Local setup could not be read",
        live: "Kelp could not read the saved local setup.",
        detail:
          "Retry the local setup, or use Hosted for this launch. Hosted does not change what is saved on this computer.",
        tone: "error",
        note: HOSTED_FAILURE_NOTE,
      };
    case "setup_busy":
      return {
        heading: "Setup already in progress",
        live: "Another setup is already in progress.",
        detail: "Wait for the other setup to finish, then retry.",
        tone: "error",
      };
    case "model_access_unavailable":
      return {
        heading: "Model access is not configured",
        live: "The local runtime has no model access.",
        detail:
          "Local setup stays off and nothing is saved. Retry, or use Hosted for this launch.",
        tone: "error",
        note: HOSTED_FAILURE_NOTE,
      };
    case "start_failed":
      return {
        heading: "Local runtime did not start",
        live: "Kelp could not start the local runtime.",
        detail:
          "Nothing was saved. Retry, or use Hosted for this launch.",
        tone: "error",
        note: HOSTED_FAILURE_NOTE,
      };
    case "save_failed":
      return {
        heading: "Local setup was not saved",
        live: "Kelp could not save the local setup.",
        detail:
          "Retry to save it, or use Hosted for this launch.",
        tone: "error",
        note: HOSTED_FAILURE_NOTE,
      };
  }
}

/**
 * The actions a state offers, in render order. Hosted is deliberately absent
 * for `runtime_invalid` (bad package), `setup_busy` (another setup owns the
 * runtime), `starting`, and every unverified state — Hosted is only offered
 * once the package is verified and the failure is recoverable.
 */
export function actionsFor(view: SetupView): SetupAction[] {
  if (view.kind === "loading") return ["quit"];
  if (view.kind === "unverified") return ["retry", "quit"];

  switch (view.status) {
    case "choose":
      return ["choose_local", "use_hosted", "quit"];
    case "starting":
      return ["quit"];
    case "runtime_invalid":
    case "setup_busy":
      return ["retry", "quit"];
    case "state_invalid":
    case "model_access_unavailable":
    case "start_failed":
    case "save_failed":
      return ["retry", "use_hosted", "quit"];
  }
}

function labelFor(action: SetupAction, view: SetupView): string {
  switch (action) {
    case "choose_local":
      return "Set up Local";
    case "retry":
      return "Retry";
    case "use_hosted":
      return view.kind === "status" && view.status === "choose"
        ? "Continue with Hosted"
        : "Use Hosted for this launch";
    case "quit":
      return "Quit";
  }
}

function variantFor(action: SetupAction): "primary" | "secondary" | "quiet" {
  if (action === "choose_local") return "primary";
  if (action === "quit") return "quiet";
  return "secondary";
}

function stateKey(view: SetupView): string {
  return view.kind === "status" ? view.status : view.kind;
}

/** A backgrounded window must not burn status reads; the deadline still runs. */
function windowIsHidden(): boolean {
  return (
    typeof document !== "undefined" && document.visibilityState === "hidden"
  );
}

export type SetupInvoke = (
  command: string,
  args?: Record<string, unknown>,
) => Promise<unknown>;

export interface SetupProps {
  /**
   * The IPC seam. The Tauri entry passes nothing and the component uses the
   * real `invoke`; tests pass a recorder. Commands are always argument-free.
   */
  invoke?: SetupInvoke;
  /** How long to wait between `starting` re-checks (default 750 ms). */
  pollIntervalMs?: number;
  /** How many `starting` re-checks before failing closed (default 240). */
  maxStartingPolls?: number;
  /**
   * Absolute wall-clock budget for one `starting` episode (default 180 s).
   * Independent of tick count, pending actions, and single invokes.
   */
  startingDeadlineMs?: number;
}

async function invokeSetup(command: string): Promise<unknown> {
  // A plain browser tab has no IPC at all: fail closed to the unverified
  // recovery state instead of pretending a check happened.
  if (!isTauri()) throw new Error("The desktop shell is not running.");
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke(command);
}

export default function Setup(props: SetupProps) {
  const pollIntervalMs = props.pollIntervalMs ?? 750;
  const maxStartingPolls = props.maxStartingPolls ?? 240;
  const startingDeadlineMs = props.startingDeadlineMs ?? 180_000;

  const [view, setView] = useState<SetupView>({ kind: "loading" });
  const [pending, setPending] = useState<SetupAction | null>(null);

  const invokeRef = useRef<SetupInvoke>(props.invoke ?? invokeSetup);
  invokeRef.current = props.invoke ?? invokeSetup;

  const alive = useRef(true);
  /** Mutating setup actions serialize here; Quit deliberately bypasses it. */
  const actionInFlight = useRef(false);
  const quitInFlight = useRef(false);
  /** Latest mutation token: older reads/results are discarded, never applied. */
  const generation = useRef(0);
  /** Mirrors `pending` for async code that must not wait for a render. */
  const pendingRef = useRef<SetupAction | null>(null);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const setPendingAction = useCallback((action: SetupAction | null) => {
    pendingRef.current = action;
    setPending(action);
  }, []);

  /**
   * Fold a command result into the view. `undefined`/`null` is the success
   * path for actions — Rust closes the window and the promise resolves as it
   * goes away — so the last view stays put. The same shape from the initial
   * check is unexpected and fails closed.
   */
  const applyResult = useCallback(
    (source: SetupAction | "status", result: unknown) => {
      if (result === null || result === undefined) {
        if (source === "status") {
          setView({ kind: "unverified", reason: "unexpected" });
        }
        return;
      }
      const status = parseSetupStatus(result);
      if (status === null) {
        setView({ kind: "unverified", reason: "unexpected" });
        return;
      }
      setView({ kind: "status", status });
    },
    [],
  );

  // The initial check. Read-only, no arguments. The window shows neutral
  // loading until it settles; a rejection is path-free "unverified". A read
  // that settles after a newer mutation is discarded: the mutation is newer
  // authority and must not be overwritten by the older read.
  useEffect(() => {
    let cancelled = false;
    const generationAtStart = generation.current;

    void (async () => {
      try {
        const result = await invokeRef.current("setup_status");
        if (!cancelled && generationAtStart === generation.current) {
          applyResult("status", result);
        }
      } catch {
        if (!cancelled && generationAtStart === generation.current) {
          setView({ kind: "unverified", reason: "transport" });
        }
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [applyResult]);

  // Mutations. Choose/Retry/Hosted serialize among themselves; Quit is never
  // queued behind them, because a hung action must not remove the escape
  // hatch. Every mutation bumps the generation token, so a superseded mutation
  // (or a status read) that settles later is ignored rather than applied.
  const run = useCallback(
    async (action: SetupAction) => {
      if (action === "quit") {
        if (quitInFlight.current) return;
        quitInFlight.current = true;
      } else {
        if (actionInFlight.current) return;
        actionInFlight.current = true;
      }

      const token = generation.current + 1;
      generation.current = token;
      setPendingAction(action);

      try {
        const result = await invokeRef.current(ACTION_COMMANDS[action]);
        if (alive.current && token === generation.current) {
          applyResult(action, result);
        }
      } catch {
        if (alive.current && token === generation.current) {
          setView({ kind: "unverified", reason: "transport" });
        }
      } finally {
        if (action === "quit") quitInFlight.current = false;
        else actionInFlight.current = false;
        if (alive.current && token === generation.current) {
          setPendingAction(null);
        }
      }
    },
    [applyResult, setPendingAction],
  );

  // `starting` re-checks. Two independent bounds:
  //
  // - a chained timeout keeps one read in flight and stops once the status
  //   moves on (or after `maxStartingPolls` reads);
  // - an absolute wall-clock deadline fires even if a read never settles or a
  //   mutation keeps the window busy, so `starting` can never extend forever.
  //
  // Reads never start while an action is pending or the window is hidden; the
  // deadline keeps running in both cases. A read that settles under a stale
  // generation is dropped, including when it overlapped a Quit.
  useEffect(() => {
    if (view.kind !== "status" || view.status !== "starting") return;

    let cancelled = false;
    let pollTimer: ReturnType<typeof setTimeout> | undefined;
    let polls = 0;

    const schedule = () => {
      if (cancelled) return;
      pollTimer = setTimeout(poll, pollIntervalMs);
    };

    async function poll() {
      if (cancelled) return;
      if (polls >= maxStartingPolls) {
        setView({ kind: "unverified", reason: "timeout" });
        return;
      }
      if (pendingRef.current !== null || windowIsHidden()) {
        schedule();
        return;
      }

      const generationAtStart = generation.current;
      polls += 1;

      let result: unknown;
      try {
        result = await invokeRef.current("setup_status");
      } catch {
        if (!cancelled && generationAtStart === generation.current) {
          setView({ kind: "unverified", reason: "transport" });
        }
        return;
      }
      if (cancelled || generationAtStart !== generation.current) return;

      const status = parseSetupStatus(result);
      if (status === null) {
        setView({ kind: "unverified", reason: "unexpected" });
        return;
      }
      if (status === "starting") {
        schedule();
        return;
      }
      setView({ kind: "status", status });
    }

    const deadlineTimer = setTimeout(() => {
      if (!cancelled) setView({ kind: "unverified", reason: "timeout" });
    }, startingDeadlineMs);

    schedule();

    return () => {
      cancelled = true;
      if (pollTimer !== undefined) clearTimeout(pollTimer);
      clearTimeout(deadlineTimer);
    };
  }, [view, pollIntervalMs, maxStartingPolls, startingDeadlineMs]);

  const copy = setupCopy(view);
  const actions = actionsFor(view);
  const failed = copy.tone === "error";
  const noteId = copy.note ? "setup-note" : undefined;

  return (
    <main className="setup" aria-labelledby="setup-title">
      <section className="setup-card">
        <p className="setup-eyebrow">Kelp</p>
        <h1 className="setup-title" id="setup-title">
          {copy.heading}
        </h1>
        <p
          className={`setup-live setup-live--${copy.tone}`}
          role={failed ? "alert" : "status"}
          aria-live={failed ? "assertive" : "polite"}
          aria-atomic="true"
          data-setup-state={stateKey(view)}
        >
          {copy.live}
        </p>
        <p className="setup-detail">{copy.detail}</p>
        <div className="setup-actions">
          {actions.map((action) => (
            <button
              key={action}
              type="button"
              className={`setup-button setup-button--${variantFor(action)}`}
              // Quit stays operable while another action is in flight (the
              // native window controls always remain); everything else is
              // disabled until the owning action settles.
              disabled={
                action === "quit" ? pending === "quit" : pending !== null
              }
              aria-busy={pending === action || undefined}
              aria-describedby={action === "use_hosted" ? noteId : undefined}
              onClick={() => {
                void run(action);
              }}
            >
              {labelFor(action, view)}
            </button>
          ))}
        </div>
        {copy.note ? (
          <p className="setup-note" id="setup-note">
            {copy.note}
          </p>
        ) : null}
      </section>
    </main>
  );
}
