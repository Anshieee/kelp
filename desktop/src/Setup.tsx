// Kelp's Linux setup window — the only surface for first-run Local setup and
// startup recovery, plus the provider-credential section rendered beside it.
//
// The window is deliberately isolated: it owns its HTML entry (`setup.html`),
// talks to Rust through five no-argument setup commands and three credential
// commands, and never loads the chat bridge, the viewer, or the hosted API
// client. Rust is the only authority on state; this component renders whatever
// status arrives and dispatches one of the frozen actions. The setup section
// has no path, model, or provider input; the provider section owns those
// fields, and its key field is write-only — the value goes to Rust once and is
// cleared from state (and therefore from the DOM) before and after the call.
//
// Both sections fail closed with fixed, path-free and key-free copy. A
// rejection, a payload that is not one of the eight known strings (or not a
// well-formed credential status), or a check that never settles is shown as a
// recoverable failure — never as success, and never with raw IPC text. No raw
// rejection, path, or transport detail can leak into the window.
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
// - Provider mutations (`provider_key_save`, `provider_key_forget`) share the
//   same "one mutation at a time" slot: they refuse to start while a setup
//   mutation is pending, and setup mutations refuse to start while a provider
//   mutation is pending.
// - `setup_quit` is never queued behind a read or a hung mutation, so the
//   escape hatch stays operable (the native window controls always remain).
// - A status read (`setup_status` or `provider_key_status`) never *starts*
//   while a mutation is pending, but a read that was already in flight may
//   overlap a later action. Each mutation bumps a generation token; a read (or
//   superseded mutation) that settles under an older token is discarded
//   instead of overwriting the newer result. That overlap is expected, not a
//   race the UI tries to serialize.
//
// Layout and progression are derived, never invented: `stageFor` folds the
// same view into one of four phases, `setupProgress` builds a three-node
// Provider -> Start -> Ready rail from that phase plus the metadata-only
// provider status, and `providerIsRelevant` reuses `actionsFor` so the
// credential card is shown exactly where the contract still offers a fix.
// Nothing here adds a command, a status string, or a field to either wire
// contract; the rail is a rendering of state that already arrived.
//
// Accessibility: native buttons, one live region that is polite for progress
// and assertive for failures, and a heading the window landmarks point at.
// Focus moves to the heading when a new state is entered, or to the primary
// recovery action when the window enters a failure state — but never while a
// text field has focus, so typing a provider key or model is never interrupted
// (`shouldMoveFocus`). Actions are disabled while one is in flight — except
// Quit, which stays available unless Quit itself is in flight — and a ref
// guard makes a programmatic duplicate click a no-op. All motion is CSS-only,
// at most 200 ms, and switched off under `prefers-reduced-motion`.

import { useCallback, useEffect, useRef, useState } from "react";

import { initThemeMode } from "./themeMode";

// The setup window is plain CSS, so it follows the same stored/OS theme by
// publishing the semantic palette as CSS variables before the first render.
initThemeMode();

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
  // Quit is always the quiet escape hatch; each state offers at most one
  // filled primary — "Set up Local" on first run, "Retry" on recovery. Hosted
  // stays secondary because it is the one-launch alternative, not the default.
  if (action === "quit") return "quiet";
  if (action === "choose_local" || action === "retry") return "primary";
  return "secondary";
}

function stateKey(view: SetupView): string {
  return view.kind === "status" ? view.status : view.kind;
}

// ---------------------------------------------------------------------------
// Progression (derived from the existing view and provider status only)
// ---------------------------------------------------------------------------

/**
 * The window's phases, named for what the user is doing. `ready` is the
 * `choose` state ("Kelp is ready to set up"): the card is calm and the primary
 * action is available. `recovery` is every failure view. No new wire status is
 * implied — this is a projection of the eight strings plus `loading` and
 * `unverified`.
 */
export type SetupStage = "checking" | "ready" | "starting" | "recovery";

export function stageFor(view: SetupView): SetupStage {
  if (view.kind === "loading") return "checking";
  if (view.kind === "unverified") return "recovery";
  if (view.status === "choose") return "ready";
  if (view.status === "starting") return "starting";
  return "recovery";
}

export type SetupStepId = "provider" | "start" | "ready";

export type SetupStepState =
  | "done"
  | "current"
  | "upcoming"
  | "optional"
  | "failed";

export interface SetupStep {
  id: SetupStepId;
  label: string;
  state: SetupStepState;
}

export interface SetupProgress {
  stage: SetupStage;
  /** Visible step header, e.g. "Step 2 of 3 · Start" or "Recovery". */
  caption: string;
  /** 1-based index of the emphasised node (current or failed). */
  step: number;
  total: number;
  steps: SetupStep[];
}

const STEP_LABELS: Record<SetupStepId, string> = {
  provider: "Provider",
  start: "Start",
  ready: "Ready",
};

/**
 * Build the three-node rail. Rules, all derived:
 *
 * - Provider is `done` once the metadata-only status says configured, `failed`
 *   when the failure is specifically lost model access, `current` while the
 *   first status read is still running, and `optional` otherwise — Hosted
 *   never needs it, so it is never a hard prerequisite.
 * - Start is `current` for checking/ready/starting and `failed` in recovery.
 * - Ready is the destination. Rust closes this window on a successful start,
 *   so this node can never be marked current here; it stays `upcoming`.
 */
export function setupProgress(
  view: SetupView,
  provider: ProviderStatus,
): SetupProgress {
  const stage = stageFor(view);
  const modelAccessFailed =
    view.kind === "status" && view.status === "model_access_unavailable";

  const providerState: SetupStepState =
    provider.kind === "configured"
      ? "done"
      : modelAccessFailed
        ? "failed"
        : stage === "checking"
          ? "current"
          : "optional";

  const startState: SetupStepState =
    stage === "recovery"
      ? "failed"
      : stage === "checking"
        ? "upcoming"
        : "current";

  const steps: SetupStep[] = [
    { id: "provider", label: STEP_LABELS.provider, state: providerState },
    { id: "start", label: STEP_LABELS.start, state: startState },
    { id: "ready", label: STEP_LABELS.ready, state: "upcoming" },
  ];

  const emphasised = steps.findIndex(
    (step) => step.state === "current" || step.state === "failed",
  );
  const index = emphasised === -1 ? 0 : emphasised;
  const caption =
    stage === "recovery"
      ? "Recovery"
      : `Step ${index + 1} of ${steps.length} · ${steps[index].label}`;

  return {
    stage,
    caption,
    step: index + 1,
    total: steps.length,
    steps,
  };
}

/**
 * Progressive disclosure for the credential card. It is shown exactly where
 * the setup contract still offers a path that credentials can fix — the same
 * states that offer Hosted, which is derived from `actionsFor` so the two can
 * never drift. A calm starting state, a bad-package failure, a busy runtime,
 * and an unverified transport all hide it: there is nothing to type there.
 */
export function providerIsRelevant(view: SetupView): boolean {
  return view.kind === "status" && actionsFor(view).includes("use_hosted");
}

// ---------------------------------------------------------------------------
// Focus
// ---------------------------------------------------------------------------

/** The slice of `document.activeElement` the guard needs. */
export interface ActiveElementLike {
  tagName?: string;
  isContentEditable?: boolean;
}

/** The slice of an element the focus helper needs. */
export interface FocusableLike {
  focus?: (options?: { preventScroll?: boolean }) => void;
}

/**
 * Never move focus out of a field the user is typing in. This is the guard
 * that makes heading-on-entry focus management safe while a key or model is
 * being entered; it is pure so the rule is testable without a DOM.
 */
export function shouldMoveFocus(
  active: ActiveElementLike | null | undefined,
): boolean {
  if (!active) return true;
  if (active.isContentEditable === true) return false;
  const tag = (active.tagName ?? "").toUpperCase();
  return tag !== "INPUT" && tag !== "SELECT" && tag !== "TEXTAREA";
}

/**
 * Where focus belongs on entering a state: the primary action in recovery
 * (so the fix is one keystroke away), the heading everywhere else (so the new
 * status is read from the top). `unverified` is recovery: Retry is primary.
 */
export function focusPlanFor(view: SetupView): "heading" | "primary" {
  return stageFor(view) === "recovery" ? "primary" : "heading";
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

// ---------------------------------------------------------------------------
// Provider credentials
// ---------------------------------------------------------------------------

/** The picker's exact options; the Rust validator accepts these four only. */
export const PROVIDER_SERVICES = [
  "openrouter",
  "openai",
  "ollama",
  "custom",
] as const;

export type ProviderService = (typeof PROVIDER_SERVICES)[number];

/** Preset base URLs. `custom` is the only service with an editable URL. */
export const PROVIDER_BASE_URLS: Record<
  Exclude<ProviderService, "custom">,
  string
> = {
  openrouter: "https://openrouter.ai/api/v1",
  openai: "https://api.openai.com/v1",
  ollama: "http://127.0.0.1:11434/v1",
};

export function isProviderService(value: unknown): value is ProviderService {
  return (
    typeof value === "string" &&
    (PROVIDER_SERVICES as readonly string[]).includes(value)
  );
}

/**
 * What the webview may show about saved credentials. There is no key member:
 * the only key-related text is a fixed mask chosen here, never a value read
 * from IPC (which could itself be attacker-controlled).
 */
export type ProviderStatus =
  | { kind: "checking" }
  | { kind: "empty" }
  | {
      kind: "configured";
      service: ProviderService;
      model: string | null;
    }
  | { kind: "unavailable" };

const PROVIDER_MASK = "****";
const PROVIDER_FAILURE_COPY =
  "Provider credentials could not be checked or changed. Try again.";

/**
 * Accept only the metadata-only status shape Rust returns. A malformed payload,
 * an unknown service, or a non-string model fails closed to generic copy. The
 * `masked` field is checked for shape but its value is never rendered.
 */
export function parseProviderStatus(value: unknown): ProviderStatus {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return { kind: "unavailable" };
  }
  const status = value as Record<string, unknown>;
  if (typeof status.configured !== "boolean") return { kind: "unavailable" };
  if (!status.configured) return { kind: "empty" };
  if (!isProviderService(status.service)) return { kind: "unavailable" };
  if (status.model !== null && typeof status.model !== "string") {
    return { kind: "unavailable" };
  }
  if (status.base_url !== null && typeof status.base_url !== "string") {
    return { kind: "unavailable" };
  }
  if (typeof status.masked !== "string" || status.masked.length === 0) {
    return { kind: "unavailable" };
  }
  return {
    kind: "configured",
    service: status.service,
    model: status.model as string | null,
  };
}

const SERVICE_LABELS: Record<ProviderService, string> = {
  openrouter: "OpenRouter",
  openai: "OpenAI",
  ollama: "Ollama/local",
  custom: "Custom (OpenAI-compatible)",
};

/**
 * Short state word for the credential card. Fixed strings, never derived from
 * a payload — an unreadable status still only ever says "Unavailable".
 */
const PROVIDER_PILL: Record<ProviderStatus["kind"], string> = {
  checking: "Checking",
  empty: "Not configured",
  configured: "Configured",
  unavailable: "Unavailable",
};

/** Fixed, key-free copy. The only dynamic pieces are service/model strings. */
export function providerCopy(status: ProviderStatus): string {
  if (status.kind === "checking") {
    return "Checking saved provider credentials.";
  }
  if (status.kind === "empty") {
    return "No provider credentials are saved on this computer.";
  }
  if (status.kind === "unavailable") return PROVIDER_FAILURE_COPY;
  const model = status.model ? ` Model: ${status.model}.` : "";
  return `Configured for ${SERVICE_LABELS[status.service]}.${model} Key: ${PROVIDER_MASK}.`;
}

export interface SetupProps {
  /**
   * The IPC seam. The Tauri entry passes nothing and the component uses the
   * real `invoke`; tests pass a recorder. Setup commands are argument-free;
   * only `provider_key_save` carries arguments (service, baseUrl, model, key).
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

async function invokeSetup(
  command: string,
  args?: Record<string, unknown>,
): Promise<unknown> {
  // A plain browser tab has no IPC at all: fail closed to the unverified
  // recovery state instead of pretending a check happened.
  if (!isTauri()) throw new Error("The desktop shell is not running.");
  const { invoke } = await import("@tauri-apps/api/core");
  // Setup commands carry no arguments; the credential save carries one payload.
  return args === undefined ? invoke(command) : invoke(command, args);
}

export default function Setup(props: SetupProps) {
  const pollIntervalMs = props.pollIntervalMs ?? 750;
  const maxStartingPolls = props.maxStartingPolls ?? 240;
  const startingDeadlineMs = props.startingDeadlineMs ?? 180_000;

  const [view, setView] = useState<SetupView>({ kind: "loading" });
  const [pending, setPending] = useState<SetupAction | null>(null);

  const [providerService, setProviderService] =
    useState<ProviderService>("openrouter");
  const [customUrl, setCustomUrl] = useState("");
  const [model, setModel] = useState("");
  /** The key lives only in this state until a save starts, never in a result. */
  const [key, setKey] = useState("");
  const [providerStatus, setProviderStatus] =
    useState<ProviderStatus>({ kind: "checking" });
  const [providerBusy, setProviderBusy] = useState(false);

  const invokeRef = useRef<SetupInvoke>(props.invoke ?? invokeSetup);
  invokeRef.current = props.invoke ?? invokeSetup;

  /**
   * Provider commands use the same IPC seam but do carry arguments. Taking a
   * local copy keeps the setup command sites argument-free and the two wire
   * contracts visibly separate.
   */
  const callProvider = useCallback(
    (command: string, args?: Record<string, unknown>) => {
      const invoke = invokeRef.current;
      return invoke(command, args);
    },
    [],
  );

  const alive = useRef(true);
  /** Mutating setup actions serialize here; Quit deliberately bypasses it. */
  const actionInFlight = useRef(false);
  const quitInFlight = useRef(false);
  /** Mirrors `providerBusy` for async code that must not wait for a render. */
  const providerInFlight = useRef(false);
  /** Latest mutation token: older reads/results are discarded, never applied. */
  const generation = useRef(0);
  /** Provider reads use their own token so setup reads keep their semantics. */
  const providerGeneration = useRef(0);
  /** Mirrors `pending` for async code that must not wait for a render. */
  const pendingRef = useRef<SetupAction | null>(null);

  /** Focus targets: the heading and whichever action is this state's primary. */
  const headingRef = useRef<HTMLHeadingElement | null>(null);
  const primaryRef = useRef<HTMLButtonElement | null>(null);
  /** The last state focus was considered for; guards repeated effect runs. */
  const focusedState = useRef<string | null>(null);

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

  // The provider check is read-only and metadata-only. It starts once, on
  // mount, and never while a mutation owns the slot. A rejection or a payload
  // that is not the exact status shape fails closed to fixed generic copy; no
  // error text is ever carried into state.
  useEffect(() => {
    let cancelled = false;
    const token = providerGeneration.current;

    void (async () => {
      if (
        providerInFlight.current ||
        actionInFlight.current ||
        quitInFlight.current
      ) {
        return;
      }
      try {
        const result = await callProvider("provider_key_status");
        if (
          !cancelled &&
          alive.current &&
          token === providerGeneration.current
        ) {
          setProviderStatus(parseProviderStatus(result));
        }
      } catch {
        if (
          !cancelled &&
          alive.current &&
          token === providerGeneration.current
        ) {
          setProviderStatus({ kind: "unavailable" });
        }
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [callProvider]);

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
        if (actionInFlight.current || providerInFlight.current) return;
        actionInFlight.current = true;
      }

      const token = generation.current + 1;
      generation.current = token;
      // A provider read already in flight is now stale for the same reason a
      // setup read is: this mutation is the newer authority.
      providerGeneration.current += 1;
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

  // Provider save. The key is copied into exactly one command payload and
  // removed from React state before the call is even started, so no in-flight
  // or failed request can leave it in the DOM. Only four fields are sent: the
  // service id, the resolved base URL, the model, and that one key value.
  const saveProvider = useCallback(async () => {
    if (
      providerInFlight.current ||
      actionInFlight.current ||
      quitInFlight.current
    ) {
      return;
    }
    if (
      !isProviderService(providerService) ||
      model.trim() === "" ||
      key === "" ||
      (providerService === "custom" && customUrl.trim() === "")
    ) {
      setProviderStatus({ kind: "unavailable" });
      return;
    }

    const submittedKey = key;
    setKey("");
    providerInFlight.current = true;
    setProviderBusy(true);
    generation.current += 1;
    const token = providerGeneration.current + 1;
    providerGeneration.current = token;

    const baseUrl =
      providerService === "custom"
        ? customUrl.trim()
        : PROVIDER_BASE_URLS[providerService];

    try {
      const result = await callProvider("provider_key_save", {
        service: providerService,
        baseUrl,
        model: model.trim(),
        key: submittedKey,
      });
      if (!alive.current || token !== providerGeneration.current) return;
      const parsed = parseProviderStatus(result);
      setProviderStatus(
        parsed.kind === "configured" || parsed.kind === "empty"
          ? parsed
          : { kind: "unavailable" },
      );
    } catch {
      if (alive.current && token === providerGeneration.current) {
        setProviderStatus({ kind: "unavailable" });
      }
    } finally {
      providerInFlight.current = false;
      if (alive.current) setProviderBusy(false);
    }
  }, [callProvider, customUrl, key, model, providerService]);

  // Forget is deliberately separate: no arguments, and it is offered only
  // when the last trustworthy status said a credential is configured.
  const forgetProvider = useCallback(async () => {
    if (
      providerInFlight.current ||
      actionInFlight.current ||
      quitInFlight.current
    ) {
      return;
    }
    providerInFlight.current = true;
    setProviderBusy(true);
    generation.current += 1;
    const token = providerGeneration.current + 1;
    providerGeneration.current = token;

    try {
      await callProvider("provider_key_forget");
      if (!alive.current || token !== providerGeneration.current) return;
      setProviderStatus({ kind: "empty" });
      setKey("");
      setModel("");
      setCustomUrl("");
    } catch {
      if (alive.current && token === providerGeneration.current) {
        setProviderStatus({ kind: "unavailable" });
      }
    } finally {
      providerInFlight.current = false;
      if (alive.current) setProviderBusy(false);
    }
  }, [callProvider]);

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
      if (
        pendingRef.current !== null ||
        providerInFlight.current ||
        windowIsHidden()
      ) {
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

  const stage = stageFor(view);
  const progress = setupProgress(view, providerStatus);

  // Focus follows state entry, never the user's typing. Opening the window
  // leaves focus alone (the first run of this effect only records the state),
  // a field with focus blocks the move, and recovery lands on the primary
  // action because Retry is the fix. This runs after the render that installed
  // the new refs, so the target already exists.
  useEffect(() => {
    const key = stateKey(view);
    if (focusedState.current === key) return;
    const first = focusedState.current === null;
    focusedState.current = key;
    if (first) return;
    if (typeof document === "undefined") return;
    if (
      !shouldMoveFocus(
        document.activeElement as ActiveElementLike | null | undefined,
      )
    ) {
      return;
    }
    const plan = focusPlanFor(view);
    const target: FocusableLike | null | undefined =
      plan === "primary"
        ? (primaryRef.current ?? headingRef.current)
        : headingRef.current;
    target?.focus?.({ preventScroll: true });
  }, [view]);

  const copy = setupCopy(view);
  const actions = actionsFor(view);
  const failed = copy.tone === "error";
  // Hosted is the only action that points at the caveat; the slot always
  // exists, so the reference resolves in every state that offers Hosted.
  const noteId = "setup-note";

  return (
    <main className="setup" aria-labelledby="setup-title">
      <section
        className="setup-card"
        data-setup-stage={stage}
        data-setup-step={progress.step}
      >
        <p className="setup-eyebrow">Kelp</p>
        <h1 className="setup-title" id="setup-title" ref={headingRef} tabIndex={-1}>
          {copy.heading}
        </h1>
        <div className="setup-progress">
          <p className="setup-caption" data-setup-caption={stage}>
            {progress.caption}
          </p>
          {/* The caption carries the same information in text; the rail is the
              visual companion, so it stays out of the accessibility tree. */}
          <ol className="setup-steps" aria-hidden="true">
            {progress.steps.map((step) => (
              <li
                key={step.id}
                className={`setup-step setup-step--${step.state}`}
                data-step={step.id}
                data-step-state={step.state}
              >
                <span className="setup-step-mark" />
                <span className="setup-step-label">{step.label}</span>
              </li>
            ))}
          </ol>
        </div>
        <div className="setup-status">
          {stage === "starting" ? (
            <span className="setup-spinner" aria-hidden="true" />
          ) : null}
          <p
            className={`setup-live setup-live--${copy.tone}`}
            role={failed ? "alert" : "status"}
            aria-live={failed ? "assertive" : "polite"}
            aria-atomic="true"
            data-setup-state={stateKey(view)}
          >
            {copy.live}
          </p>
        </div>
        <p className="setup-detail">{copy.detail}</p>
        <div className="setup-actions">
          {actions.map((action) => {
            const variant = variantFor(action);
            return (
              <button
                key={action}
                type="button"
                className={`setup-button setup-button--${variant}`}
                ref={variant === "primary" ? primaryRef : undefined}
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
            );
          })}
        </div>
        {/* The slot is always present so a state that has a caveat and one
            that does not share the same card height. */}
        <div className="setup-note-slot" id={noteId}>
          {copy.note ? <p className="setup-note">{copy.note}</p> : null}
        </div>
      </section>

      {providerIsRelevant(view) ? (
        <section
          className="provider-card"
          aria-labelledby="provider-title"
          data-provider-state={providerStatus.kind}
        >
          <div className="provider-heading">
            <h2 className="provider-title" id="provider-title">
              Provider credentials
            </h2>
            <span className="provider-pill">{PROVIDER_PILL[providerStatus.kind]}</span>
          </div>
          <p className="provider-summary">{providerCopy(providerStatus)}</p>
          <div className="provider-fields">
            <label className="provider-field">
              <span>Service</span>
              <select
                data-provider-field="service"
                value={providerService}
                onChange={(event) =>
                  setProviderService(event.target.value as ProviderService)
                }
              >
                {PROVIDER_SERVICES.map((service) => (
                  <option key={service} value={service}>
                    {SERVICE_LABELS[service]}
                  </option>
                ))}
              </select>
            </label>
            {providerService === "custom" ? (
              <label className="provider-field">
                <span>Base URL</span>
                <input
                  data-provider-field="base-url"
                  type="url"
                  value={customUrl}
                  onChange={(event) => setCustomUrl(event.target.value)}
                  autoComplete="off"
                />
              </label>
            ) : null}
            <label className="provider-field">
              <span>Model</span>
              <input
                data-provider-field="model"
                type="text"
                value={model}
                onChange={(event) => setModel(event.target.value)}
                autoComplete="off"
              />
            </label>
            <label className="provider-field">
              <span>API key</span>
              <input
                data-provider-field="key"
                type="password"
                value={key}
                onChange={(event) => setKey(event.target.value)}
                autoComplete="off"
                aria-describedby="provider-key-note"
              />
            </label>
          </div>
          <div className="provider-actions">
            <button
              type="button"
              className="provider-button provider-button--primary"
              disabled={providerBusy || pending !== null}
              aria-busy={providerBusy || undefined}
              onClick={() => {
                void saveProvider();
              }}
            >
              Save
            </button>
            {providerStatus.kind === "configured" ? (
              <button
                type="button"
                className="provider-button provider-button--quiet"
                disabled={providerBusy || pending !== null}
                onClick={() => {
                  void forgetProvider();
                }}
              >
                Forget
              </button>
            ) : null}
          </div>
          <p className="provider-note" id="provider-key-note">
            Keys are write-only: they are never displayed and are cleared after a
            save.
          </p>
        </section>
      ) : null}
    </main>
  );
}
