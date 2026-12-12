import { useCallback, useEffect, useRef, useState } from "react";
import {
  bridge,
  createThread,
  decideApproval,
  getThread,
  listThreads,
  messageText,
  NO_BRIDGE,
  parseBackendMode,
  parseHostedGenerationReceipt,
  parseSignOutReceipt,
  retryTurn,
  sendTurn,
  stopTurn,
  type ApiFailure,
  type BackendMode,
  type ChatEvent,
  type HostedGeneration,
  type Message,
  type SignOutReceipt,
  type StreamState,
  type Thread,
} from "./bridge";
import { DEBUG_CARD_SESSION, applyEvent, dismissCardMessage, injectDebugCard, isToolBlock, withSyntheticCards } from "./chatEvents";
import { isTauri } from "./tauri";

export type Phase = "loading" | "signed-out" | "ready" | "error";

/** A live turn may go this long without any content or lifecycle frame before
 *  the client declares it failed and gives the composer back. */
const TURN_SILENCE_TIMEOUT_MS = 120_000;

// The composer can only pass a token minted for its exact selection. Thread
// ids alone would let a handler captured in A post into a later A after A→B→A.
declare const sendTargetBrand: unique symbol;
type SendTarget = Readonly<{ [sendTargetBrand]: true }>;
declare const emptyCreateTargetBrand: unique symbol;
type EmptyCreateTarget = Readonly<{ [emptyCreateTargetBrand]: true }>;
const mintSendTarget = () => Object.freeze({}) as SendTarget;
type DispatchResult = "accepted" | "blocked" | "failed";
type Selection = {
  readonly threadId: string | null;
  readonly generation: HostedGeneration | undefined;
  target: SendTarget;
  transcriptCursor: number | null;
  lifecycleCursor: number | null;
  catchUpThrough: number | null;
  registrationAck: boolean;
  armed: boolean;
  ready: boolean;
  interrupted: boolean;
  opening: Promise<SendTarget | null> | null;
  pending: boolean;
  busy: boolean;
  turnId: string | null;
};

/**
 * The fixed warning the Hosted sign-in dialog can show after an explicit
 * sign-out. Only these two states exist; the dialog owns the copy, so no IPC
 * error or response body is ever rendered.
 *
 * - `revocation_unconfirmed` — Rust dropped the local session, but the
 *   best-effort server DELETE was not acknowledged.
 * - `sign_out_unverified` — the IPC rejected, or its reply was missing or
 *   malformed, so even the local Rust teardown cannot be claimed.
 */
export type SignOutNoticeCode = "revocation_unconfirmed" | "sign_out_unverified";

// A later noisy outcome may not lower an earlier warning; only an accepted
// sign-in retires the notice.
const NOTICE_SEVERITY: Record<SignOutNoticeCode, number> = {
  revocation_unconfirmed: 1,
  sign_out_unverified: 2,
};

function raiseSignOutNotice(
  current: SignOutNoticeCode | null,
  next: SignOutNoticeCode,
): SignOutNoticeCode {
  if (current && NOTICE_SEVERITY[current] >= NOTICE_SEVERITY[next]) return current;
  return next;
}

/**
 * Classify a parsed receipt. `confirmed` and `not_needed` are quiet; a missing
 * or unusable receipt is its own, weaker claim (no local invalidation proof).
 */
function noticeForReceipt(receipt: SignOutReceipt | null): SignOutNoticeCode | null {
  if (!receipt) return "sign_out_unverified";
  return receipt.revocation === "unconfirmed" ? "revocation_unconfirmed" : null;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

const optionalText = (value: unknown) => value == null || typeof value === "string";
const optionalTextFields = (record: Record<string, unknown>, keys: string[]) =>
  keys.every((key) => optionalText(record[key]));

function isSnapshotBlock(block: unknown): boolean {
  if (!isRecord(block) || typeof block.type !== "string" || !block.type) return false;
  switch (block.type) {
    case "text":
      return optionalText(block.text);
    case "tool_call":
      return optionalTextFields(block, ["label", "tool", "summary", "status", "call_id"]) &&
        (block.session == null || (isRecord(block.session) && optionalTextFields(block.session, ["id", "url"]))) &&
        (block.duration_ms == null || typeof block.duration_ms === "number");
    case "approval": {
      const approval = block.approval;
      return isRecord(approval) && typeof approval.id === "string" &&
        optionalTextFields(approval, ["title", "rationale", "summary", "status"]) &&
        (approval.effects == null || (Array.isArray(approval.effects) &&
          approval.effects.every((value) => typeof value === "string")));
    }
    case "artifact":
      return isRecord(block.artifact) && optionalTextFields(block.artifact, ["filename", "handle"]);
    default:
      // Unknown block types are intentionally ignored by MessageBody.
      return true;
  }
}

function isSnapshotMessages(messages: unknown): messages is Message[] {
  const ids = new Set<string>();
  return Array.isArray(messages) && messages.every((message) => {
    if (!isRecord(message) || typeof message.id !== "string" || !message.id ||
        ids.has(message.id) ||
        (message.role !== "user" && message.role !== "assistant") ||
        !Array.isArray(message.blocks) || !message.blocks.every(isSnapshotBlock)) return false;
    ids.add(message.id);
    const { sources } = message;
    return sources == null || (Array.isArray(sources) && sources.every((source) =>
      isRecord(source) && optionalTextFields(source, ["title", "url", "kind"])));
  });
}

function mergeSnapshotPage(current: Message[], page: Message[], synthetic: Message[], keepOlder: boolean): Message[] {
  const syntheticIds = new Set(synthetic.map(({ id }) => id));
  const byId = new Map(page.filter(({ id }) => !syntheticIds.has(id)).map((message) => [message.id, message]));
  const prefix: Message[] = [];
  if (keepOlder) {
    for (const message of current) {
      // The latest page is chronological. Its first overlap bounds the
      // preserved prefix; when the page has rolled past it, keep it all.
      if (byId.has(message.id)) break;
      if (!syntheticIds.has(message.id)) prefix.push(message);
    }
  }
  return withSyntheticCards([...prefix, ...byId.values()], synthetic);
}

let counter = 0;
/** Tauri's webview is a secure context, but keep a fallback for a plain tab. */
export function clientTurnId(): string {
  const uuid = globalThis.crypto?.randomUUID?.();
  if (uuid) return `ct-${uuid}`;
  counter += 1;
  return `ct-${Date.now().toString(36)}-${counter}`;
}

export function useChat() {
  const [phase, setPhase] = useState<Phase>("loading");
  const phaseRef = useRef<Phase>("loading");
  const changePhase = useCallback((next: Phase) => {
    phaseRef.current = next;
    setPhase(next);
  }, []);
  // Which backend Rust reports. Null until the explicit lookup answers, and
  // null again if that answer is unusable — never defaulted to hosted.
  const [mode, setMode] = useState<BackendMode | null>(null);
  const [failure, setFailure] = useState<ApiFailure | null>(null);
  // Kept out of `failure` on purpose: a successful background refresh clears
  // `failure`, and that must never dismiss a sign-out warning.
  const [signOutNotice, setSignOutNotice] = useState<SignOutNoticeCode | null>(null);
  // True from a Hosted sign-out's invocation until its receipt settles. The
  // mounted dialog uses it to keep the sign-in action inert, so a pasted
  // bearer stays where the owner put it.
  const [signOutPending, setSignOutPending] = useState(false);
  const [threads, setThreads] = useState<Thread[]>([]);
  const threadsRef = useRef<Thread[]>([]);
  const [selection, setSelection] = useState<Selection | null>(null);
  const [sendTarget, setSendTarget] = useState<SendTarget | null>(null);
  const [emptyCreateTarget, setEmptyCreateTarget] = useState<EmptyCreateTarget | null>(null);
  const emptyCreateTargetRef = useRef<EmptyCreateTarget | null>(null);
  const [dispatchPending, setDispatchPending] = useState(false);
  const [messages, setMessages] = useState<Message[]>([]);
  const messagesRef = useRef<Message[]>([]);
  useEffect(() => {
    messagesRef.current = messages;
  }, [messages]);
  const [streamState, setStreamState] = useState<string>("closed");
  const [busy, setBusy] = useState(false);
  const [turnId, setTurnId] = useState<string | null>(null);
  const [turnStatus, setTurnStatus] = useState<string | null>(null);
  const [lifecyclePending, setLifecyclePending] = useState(false);

  const selectionRef = useRef<Selection | null>(null);

  const failTurn = useCallback((item: Selection, code: string, message: string) => {
    item.busy = false;
    item.pending = false;
    setBusy(false);
    setTurnStatus("error");
    if (selectionRef.current === item) setDispatchPending(false);
    setFailure({ status: 0, code, message, retryable: true });
    const ended = item.turnId;
    if (ended === null) return;
    setMessages((current) => {
      let touched = false;
      const next = current.map((entry) => {
        if (entry.role !== "assistant" || entry.turn_id !== ended || entry.status === "error") return entry;
        touched = true;
        return { ...entry, status: "error" };
      });
      return touched ? next : current;
    });
  }, []);

  // The single turn watchdog: any transcript update restarts it, and a
  // finished turn drops `busy` so it cannot fire. A silent turn is failed
  // locally, which restores Send and offers the turn retry.
  useEffect(() => {
    if (!busy) return;
    const timer = setTimeout(() => {
      const item = selectionRef.current;
      if (!item?.busy) return;
      failTurn(item, "turn_timeout", "The reply failed: the server went quiet. Retry the turn.");
    }, TURN_SILENCE_TIMEOUT_MS);
    return () => clearTimeout(timer);
  }, [busy, failTurn, messages, turnId]);
  const listenReady = useRef<(() => Promise<boolean>) | null>(null);
  const nativeTail = useRef<Promise<void>>(Promise.resolve());
  const registration = useRef<{ threadId: string; generation: HostedGeneration | undefined } | null>(null);
  // `undefined` means Local, or no verified Hosted authority. Mode determines
  // which of those applies; neither an event nor a failed IPC mints authority.
  const generationRef = useRef<HostedGeneration | undefined>(undefined);
  const lastGeneration = useRef<HostedGeneration | undefined>(undefined);
  const rejectedGeneration = useRef<HostedGeneration | undefined>(undefined);
  const generationRead = useRef(0);
  const reconcileRef = useRef<(() => Promise<boolean>) | null>(null);
  const listDirty = useRef(false);
  // Mirror of `mode` for callbacks that must not read a stale render. Every
  // chat action checks it before issuing IPC, so a programmatic caller cannot
  // run ahead of the explicit lookup the UI depends on.
  const modeRef = useRef<BackendMode | null>(null);
  // Attempt order for explicit auth transitions, stamped at invocation. A
  // newer sign-out makes an older sign-in result stale whether it succeeds or
  // fails, so a late IPC answer cannot clear a warning or reopen the UI.
  const authEpoch = useRef(0);
  const signingIn = useRef(false);
  // A render's handlers cannot regain permission just because a rejected
  // replacement made the same committed session usable again.
  const [actionAuthority, setActionAuthority] = useState<object | null>(() => ({}));
  const actionAuthorityRef = useRef(actionAuthority);
  const publishActionAuthority = useCallback((next: object | null) => {
    actionAuthorityRef.current = next;
    setActionAuthority(next);
  }, []);
  const canUseRenderedActions = useCallback(
    () => actionAuthority !== null && actionAuthorityRef.current === actionAuthority,
    [actionAuthority],
  );
  // The in-flight Hosted sign-out, tagged with the attempt that owns it. A
  // caller joins it only while that same attempt is still current; a logout
  // issued after a new session is a fresh call, never the old promise.
  const pendingSignOut = useRef<{ epoch: number; promise: Promise<boolean> } | null>(null);
  // Mirror of `signOutPending` for the callbacks that refuse new work.
  const signOutPendingRef = useRef(false);
  // Explicit Hosted logout gate. Set the moment the owner asks to sign out and
  // cleared only by an accepted sign-in: reads, snapshots, chat actions, and
  // event-driven refreshes stay refused, because Rust may still hold cookies
  // for the session that was deliberately left (for example when the IPC
  // rejected, or when the best-effort server DELETE was unconfirmed).
  const explicitLogout = useRef(false);
  // True when an explicit logout (or a newer auth attempt) superseded the
  // operation that stamped `attempt`. Every async completion checks this
  // before touching session state.
  const isStale = useCallback(
    (attempt: number) => explicitLogout.current || authEpoch.current !== attempt,
    [],
  );
  const canReadProjection = useCallback(
    () => Boolean(modeRef.current) && isTauri() && phaseRef.current === "ready" &&
      !explicitLogout.current && (modeRef.current === "local" || generationRef.current !== undefined),
    [],
  );
  const canWork = useCallback(
    () => canReadProjection() && !signingIn.current,
    [canReadProjection],
  );
  const isCurrent = useCallback(
    (item: Selection) => selectionRef.current === item && canWork(),
    [canWork],
  );
  const isCurrentTarget = useCallback((target: SendTarget) => {
    const item = selectionRef.current;
    return item !== null && item.target === target && isCurrent(item);
  }, [isCurrent]);
  const syncEmptyCreateTarget = useCallback(() => {
    const prior = emptyCreateTargetRef.current;
    const next = actionAuthorityRef.current && canWork() && !selectionRef.current && threadsRef.current.length === 0
      ? prior ?? Object.freeze({}) as EmptyCreateTarget
      : null;
    if (next === prior) return;
    emptyCreateTargetRef.current = next;
    setEmptyCreateTarget(next);
  }, [canWork]);
  const isCurrentEmptyTarget = useCallback((target: EmptyCreateTarget | null) =>
    target !== null && target === emptyCreateTargetRef.current && actionAuthorityRef.current !== null && canWork() &&
      !selectionRef.current && threadsRef.current.length === 0, [canWork]);

  // Only registration/close IPC is serialized, not GETs or HTTP SSE headers.
  // If a different-ID close has already started, a later open must follow it
  // even if the later selection happens to be for that close's ID again.
  const nativeTransition = useCallback(<T,>(run: () => Promise<T>) => {
    const result = nativeTail.current.then(run);
    nativeTail.current = result.then(() => {}, () => {});
    return result;
  }, []);
  const closeOtherStream = useCallback(async (next: string | null) => {
    const prior = registration.current;
    if (!prior || prior.threadId === next) return;
    registration.current = null;
    try {
      await bridge.closeStream(prior.threadId, prior.generation);
    } catch {
      // A best-effort close cannot block selection or replace its failure.
    }
  }, []);
  const replaceSelection = useCallback((next: Selection | null) => {
    selectionRef.current = next;
    syncEmptyCreateTarget();
    setSelection(next);
    setSendTarget(null);
    setDispatchPending(false);
    setMessages([]);
    setBusy(false);
    setTurnId(null);
    setTurnStatus(null);
    setLifecyclePending(false);
    setStreamState(next?.threadId ? "connecting" : "closed");
    void nativeTransition(async () => {
      if (selectionRef.current === next) await closeOtherStream(next?.threadId ?? null);
    });
  }, [closeOtherStream, nativeTransition, syncEmptyCreateTarget]);
  const reserveSelection = useCallback((threadId: string | null) => {
    const next: Selection = {
      threadId,
      generation: generationRef.current,
      target: mintSendTarget(),
      transcriptCursor: null,
      lifecycleCursor: null,
      catchUpThrough: null,
      registrationAck: false,
      armed: false,
      ready: false,
      interrupted: false,
      opening: null,
      pending: false,
      busy: false,
      turnId: null,
    };
    replaceSelection(next);
    return next;
  }, [replaceSelection]);
  // Fabricated computer cards, per thread: scaffolding for the debug trigger
  // until the backend emits `surface: "computer"`. They never reach chat.db,
  // and they are re-injected on return because the transcript is the wrong
  // place for them to survive. Cleared on sign-out and on reload.
  const syntheticRef = useRef<Map<string, Message[]>>(new Map());

  const sameGeneration = useCallback((generation: HostedGeneration | undefined) =>
    modeRef.current === "local" || (generation !== undefined && generation === generationRef.current), []);

  const clearHostedProjection = useCallback((nativeRetired: boolean) => {
    generationRef.current = undefined;
    generationRead.current++;
    // Only confirmed retirement lets us forget the registration. On a
    // hint/invalid read it might still exist, so close it with its own stamp.
    if (nativeRetired) registration.current = null;
    listDirty.current = false;
    publishActionAuthority(null);
    replaceSelection(null);
    syntheticRef.current.clear();
    threadsRef.current = [];
    setThreads([]);
    setFailure(null);
    changePhase("loading");
  }, [changePhase, publishActionAuthority, replaceSelection]);

  const generationFailure = useCallback((error: unknown, generation: HostedGeneration | undefined) => {
    if ((error as Partial<ApiFailure> | null)?.code !== "hosted_session_changed" ||
        modeRef.current !== "hosted") return false;
    if (!explicitLogout.current && generation !== undefined &&
        (sameGeneration(generation) || generation === lastGeneration.current) &&
        generation !== rejectedGeneration.current) {
      // Unlike a notification, a native admission refusal proves this
      // generation has retired. A lagging/malformed metadata reply cannot
      // reinstall it or cause a loop of rejected reads.
      rejectedGeneration.current = generation;
      clearHostedProjection(true);
      if (!signingIn.current) void reconcileRef.current?.();
    }
    return true;
  }, [clearHostedProjection, sameGeneration]);

  /**
   * Ask Rust which backend this window talks to, before any chat call. The
   * answer drives auth and the Computer viewer; an unknown, missing, or
   * rejected answer is a hard error, never a guess at hosted.
   */
  const lookupMode = useCallback(async (): Promise<BackendMode | null> => {
    // The backend cannot change under a live window. Once Rust has confirmed
    // it, reuse that answer instead of re-asking; a failed lookup (null) still
    // retries on the next explicit Retry.
    if (modeRef.current) return modeRef.current;
    try {
      const resolved = parseBackendMode(await bridge.backendMode());
      modeRef.current = resolved;
      setMode(resolved);
      if (!resolved) {
        setFailure({
          status: 0,
          code: "unknown_backend_mode",
          message: "The desktop bridge reported an unknown backend mode.",
          retryable: true,
        });
        changePhase("error");
      } else {
        setFailure((previous) =>
          previous?.code === "unknown_backend_mode" || previous?.code === NO_BRIDGE.code
            ? null
            : previous,
        );
      }
      return resolved;
    } catch (error) {
      const api = error as Partial<ApiFailure> | undefined;
      const bridgeMissing = api?.code === NO_BRIDGE.code;
      modeRef.current = null;
      setMode(null);
      // Keep the two failures with a stable meaning. Any other rejected
      // lookup collapses to the fixed no-mode error: echoing a low-level
      // message here could surface a sidecar URL or credential detail.
      setFailure(
        bridgeMissing
          ? { ...NO_BRIDGE }
          : {
              status: 0,
              code: "unknown_backend_mode",
              message: "The desktop bridge did not report a usable backend mode.",
              retryable: true,
            },
      );
      changePhase("error");
      return null;
    }
  }, [changePhase]);

  const fail = useCallback((error: unknown, rejectedReplacement = false) => {
    const api = error as ApiFailure;
    // A 401 means "signed out" only on the hosted server, and only after the
    // mode lookup confirmed it. Local and unknown modes never prompt for a
    // bearer, so their 401s surface as an ordinary failure instead.
    if (api?.status === 401 && modeRef.current === "hosted" && !rejectedReplacement) {
      changePhase("signed-out");
      replaceSelection(null);
      return;
    }
    setFailure(
      api?.message
        ? api
        : { status: 0, code: "unknown", message: "Something went wrong.", retryable: true },
    );
    // A transport failure means the server is unreachable, not that the UI is
    // still loading: show the error instead of a spinner forever.
    if (phaseRef.current !== "ready") changePhase("error");
  }, [changePhase, replaceSelection]);

  const listFlight = useRef<{
    attempt: number; generation: HostedGeneration | undefined; dirty: boolean; promise: Promise<boolean>;
  } | null>(null);
  const refreshThreads = useCallback((invalidated = false): Promise<boolean> => {
    // An explicit logout owns the signed-out surface until a new sign-in is
    // accepted; a list read (including one driven by a delayed chat event)
    // must not repopulate it.
    if (explicitLogout.current) return Promise.resolve(false);
    if (invalidated) listDirty.current = true;
    if (signingIn.current) return Promise.resolve(false);
    const attempt = authEpoch.current;
    const generation = generationRef.current;
    if (modeRef.current === "hosted" && generation === undefined) return Promise.resolve(false);
    const existing = listFlight.current;
    if (existing?.attempt === attempt && existing.generation === generation) {
      if (invalidated) existing.dirty = true;
      return existing.promise;
    }
    const run = async () => {
      try {
        // Retry after a failed/unknown lookup re-asks Rust first: no chat
        // request may run before the mode is known.
        if (!modeRef.current && !(await lookupMode())) return false;
        if (isStale(attempt) || !sameGeneration(generation)) return false;
        do {
          // Equivalent refreshes only join. Each burst of mutations during a
          // GET makes it obsolete and needs one read started after that burst.
          flight.dirty = false;
          listDirty.current = false;
          try {
            const next = await listThreads(undefined, generation);
            if (isStale(attempt) || !sameGeneration(generation)) return false;
            if (!flight.dirty) {
              threadsRef.current = next;
              setThreads(next);
              setFailure(null);
              // Finish stalled startup without skipping Hosted sign-in.
              if (phaseRef.current === "loading" || phaseRef.current === "error") changePhase("ready");
              syncEmptyCreateTarget();
              return true;
            }
          } catch (error) {
            if (generationFailure(error, generation) || isStale(attempt) || !sameGeneration(generation)) return false;
            // This read no longer describes the list after a known mutation;
            // even its 401 cannot override the required trailing read.
            if (!flight.dirty) fail(error);
          }
        } while (flight.dirty);
        return false;
      } finally {
        if (listFlight.current === flight) listFlight.current = null;
      }
    };
    const flight = { attempt, generation, dirty: false, promise: Promise.resolve().then(run) };
    listFlight.current = flight;
    return flight.promise;
  }, [changePhase, fail, generationFailure, isStale, lookupMode, sameGeneration, syncEmptyCreateTarget]);

  // A metadata read is evidence only for its own request/attempt. Hints and
  // auth transitions invalidate an in-flight answer; generation is monotonic
  // and compared as a u64, never coerced through a JS Number.
  const readGeneration = useCallback(async (attempt: number) => {
    const read = ++generationRead.current;
    let generation: HostedGeneration | null = null;
    try {
      generation = parseHostedGenerationReceipt(await bridge.hostedSessionGeneration());
    } catch {
      // Metadata failures are local, never expose arbitrary IPC details.
    }
    if (authEpoch.current !== attempt || generationRead.current !== read) return { read, generation: undefined };
    if (generation !== null && lastGeneration.current !== undefined &&
        BigInt(generation) < BigInt(lastGeneration.current)) return { read, generation: null };
    if (generation !== null && rejectedGeneration.current !== undefined &&
        BigInt(generation) <= BigInt(rejectedGeneration.current)) return { read, generation: null };
    return { read, generation };
  }, []);

  const reconcileHosted = useCallback(async (): Promise<boolean> => {
    if (modeRef.current !== "hosted" || explicitLogout.current || signingIn.current) return false;
    const attempt = authEpoch.current;
    const { read, generation } = await readGeneration(attempt);
    if (generation === undefined || isStale(attempt) || generationRead.current !== read) return false;
    if (generation === null) {
      if (generationRef.current !== undefined) clearHostedProjection(false);
      fail({ status: 0, code: "invalid_hosted_generation",
        message: "Kelp could not verify the hosted session.", retryable: true });
      return false;
    }
    if (generation !== generationRef.current) {
      if (generationRef.current !== undefined) clearHostedProjection(true);
      lastGeneration.current = generation;
      generationRef.current = generation;
      publishActionAuthority({});
    }
    return true;
  }, [clearHostedProjection, fail, isStale, publishActionAuthority, readGeneration]);

  const recoverHosted = useCallback(async () =>
    await reconcileHosted() && await refreshThreads(), [reconcileHosted, refreshThreads]);

  const confirmReadiness = useCallback((item: Selection) => {
    if (!isCurrent(item) || item.ready || !item.armed || !item.registrationAck ||
        (item.catchUpThrough !== null && (item.lifecycleCursor ?? -1) < item.catchUpThrough)) return;
    if (item.catchUpThrough !== null) {
      item.catchUpThrough = null;
      setLifecyclePending(false);
    }
    item.ready = true;
    setSendTarget(item.target);
  }, [isCurrent]);

  const connect = useCallback(function connectSelection(
    item: Selection,
    refreshSnapshot = false,
  ): Promise<SendTarget | null> {
    const { threadId, generation } = item;
    if (!threadId || !isCurrent(item)) return Promise.resolve(null);
    if (item.opening) {
      // A terminal event may beat a delayed native command reply, and an
      // explicit open may ask for a snapshot while an earlier attempt is still
      // settling. Chain that work after the old IPC instead of dropping it.
      if (refreshSnapshot || item.interrupted) {
        return item.opening.then(() => connectSelection(item, refreshSnapshot));
      }
      return item.opening;
    }
    if (item.ready && !refreshSnapshot) return Promise.resolve(item.target);
    const authorityEpoch = authEpoch.current;
    const valid = () => isCurrent(item) && sameGeneration(generation) && authorityEpoch === authEpoch.current;
    item.ready = false;
    item.registrationAck = false;
    item.interrupted = false;
    setSendTarget(null);
    setStreamState("connecting");
    let startedRegistration = false;
    const run = (async () => {
      try {
        if (item.transcriptCursor === null || refreshSnapshot) {
          const snapshot = await getThread(threadId, generation);
          if (!valid()) return null;
          // Older Hosted snapshots do not include this field. An explicit
          // null is authoritative; a missing field says nothing about Stop.
          const snapshotThread = snapshot?.thread as (Thread & { active_turn_id?: unknown }) | undefined;
          const active = snapshotThread?.active_turn_id;
          if (snapshot?.thread?.id !== threadId ||
              !Number.isSafeInteger(snapshot.last_seq) || snapshot.last_seq < 0 ||
              (Object.hasOwn(snapshot, "has_more") && typeof snapshot.has_more !== "boolean") ||
              !isSnapshotMessages(snapshot.messages) ||
              (active !== undefined && active !== null &&
                (typeof active !== "string" || !/^[A-Za-z0-9_-]+$/.test(active)))) {
            throw { status: 0, code: "invalid_chat_snapshot", message: "The chat history could not be loaded.", retryable: true };
          }
          // The existing same-ID stream may have moved either watermark
          // during GET. Reconcile each only when the snapshot covers it.
          if (item.transcriptCursor === null || snapshot.last_seq >= item.transcriptCursor) {
            const keepOlder = item.transcriptCursor !== null && snapshot.has_more === true;
            const synthetic = [...(syntheticRef.current.get(threadId) ?? [])];
            setMessages((current) => mergeSnapshotPage(current, snapshot.messages, synthetic, keepOlder));
            item.transcriptCursor = snapshot.last_seq;
          }
          // The first legacy page has no prior lifecycle to reconcile. Start
          // at its own watermark rather than replay the thread's full history
          // or guess a turn ID. A later legacy page may be ahead of lifecycle,
          // so keep that older watermark and recover just the missing frames.
          if (item.lifecycleCursor === null ||
              (active !== undefined && snapshot.last_seq >= item.lifecycleCursor)) {
            if (typeof active === "string") {
              item.busy = true;
              item.turnId = active;
              setBusy(true);
              setTurnId(active);
              setTurnStatus(null);
            } else if (active === null && (item.busy || item.lifecycleCursor !== snapshot.last_seq)) {
              // A null active turn retires known running state. A known
              // terminal retry at the same cursor is still valid history.
              item.busy = false;
              item.turnId = null;
              setBusy(false);
              setTurnId(null);
              setTurnStatus(null);
            }
            item.lifecycleCursor = snapshot.last_seq;
          }
          // Legacy pages may reconcile text ahead of lifecycle. Withhold
          // all turn controls until a live registration has also replayed
          // through that boundary; an earlier Stop ID may already be stale.
          if (item.transcriptCursor > item.lifecycleCursor) {
            item.catchUpThrough = Math.max(item.catchUpThrough ?? 0, item.transcriptCursor);
            setLifecyclePending(true);
          }
        }
        if (!(await listenReady.current?.())) {
          throw { status: 0, code: "stream_listener_unavailable", message: "Kelp could not listen to this chat.", retryable: true };
        }
        return await nativeTransition(async () => {
          if (!valid()) return null;
          await closeOtherStream(threadId);
          if (!valid() || item.transcriptCursor === null || item.lifecycleCursor === null) return null;
          setFailure(null);
          // Native open acknowledges registry ownership, not HTTP headers.
          // Arm before IPC: replay can emit before the command reply lands.
          item.armed = true;
          item.interrupted = false;
          startedRegistration = true;
          await bridge.openStream(threadId, Math.min(item.transcriptCursor, item.lifecycleCursor), generation);
          if (sameGeneration(generation) ||
              (generation !== undefined && generation === lastGeneration.current &&
                generation !== rejectedGeneration.current)) registration.current = { threadId, generation };
          if (!valid() || !item.armed) return null;
          item.registrationAck = true;
          confirmReadiness(item);
          return item.ready ? item.target : null;
        });
      } catch (error) {
        if (!generationFailure(error, generation) && valid()) {
          if (startedRegistration) item.armed = false;
          // Release the in-flight latch before publishing the terminal state,
          // so the recovery effect can arm the next attempt.
          item.opening = null;
          setStreamState("error");
          fail(error);
        }
        return null;
      }
    })();
    item.opening = run;
    void run.then(() => { item.opening = null; });
    return run;
  }, [closeOtherStream, confirmReadiness, fail, generationFailure, isCurrent, nativeTransition, sameGeneration]);

  // A dropped stream is terminal in the native bridge, so recover it here
  // instead of waiting for a window focus. The selection keeps its resume
  // watermarks; connect() re-registers from them rather than forcing a
  // snapshot. One timer owns the next attempt, and every guard is re-checked
  // when it fires because the selection is mutated in place.
  const reconnectTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const reconnectTries = useRef(0);
  const reconnectThread = useRef<string | null>(null);
  const reconnectOpenedAt = useRef<number | null>(null);

  // Only a selection change (or unmount) cancels the pending attempt. Terminal
  // state churn for the same selection must not postpone it.
  useEffect(() => () => {
    if (reconnectTimer.current !== null) {
      clearTimeout(reconnectTimer.current);
      reconnectTimer.current = null;
    }
  }, [selection]);

  useEffect(() => {
    if (streamState === "open") {
      reconnectOpenedAt.current = Date.now();
      if (reconnectTimer.current !== null) {
        clearTimeout(reconnectTimer.current);
        reconnectTimer.current = null;
      }
      return;
    }
    if ((streamState !== "error" && streamState !== "closed") || !selection?.threadId) return;
    const item = selection;
    if (reconnectThread.current !== item.threadId) {
      reconnectThread.current = item.threadId;
      reconnectTries.current = 0;
      reconnectOpenedAt.current = null;
    }
    if (reconnectTimer.current !== null) return;
    if (explicitLogout.current || !isCurrent(item) || !sameGeneration(item.generation) || item.ready) return;
    // Only an open that stayed open earns a fresh backoff ladder.
    if (reconnectOpenedAt.current !== null && Date.now() - reconnectOpenedAt.current >= 10_000) {
      reconnectTries.current = 0;
    }
    reconnectOpenedAt.current = null;
    const arm = () => {
      const delay = Math.min(10000, 1000 * 2 ** Math.min(reconnectTries.current, 4));
      reconnectTimer.current = setTimeout(() => {
        reconnectTimer.current = null;
        if (explicitLogout.current || selectionRef.current !== item ||
            !isCurrent(item) || !sameGeneration(item.generation) || item.ready) return;
        reconnectTries.current = Math.min(reconnectTries.current + 1, 4);
        // Wait out an in-flight open instead of dropping the only attempt.
        if (item.opening || (item.armed && item.registrationAck)) { arm(); return; }
        void connect(item);
      }, delay);
    };
    arm();
  }, [connect, isCurrent, sameGeneration, selection, streamState]);

  const openThread = useCallback((threadId: string) => {
    if (!canWork() || !canUseRenderedActions() || !threadId) return Promise.resolve(null);
    const current = selectionRef.current;
    // An explicit open always refreshes the snapshot, including a same-ID
    // reopen after a lost stream. connect() keeps the existing watermarks for
    // the re-registration that follows the snapshot.
    return current?.threadId === threadId
      ? connect(current, true)
      : connect(reserveSelection(threadId));
  }, [canWork, canUseRenderedActions, connect, reserveSelection]);

  const startSession = useCallback(async (): Promise<boolean> => {
    // Explicit lookup before any chat call (reused once confirmed); `fail` has
    // already chosen signed-out or error, and only a successful load may move
    // the UI to ready.
    const attempt = authEpoch.current;
    const backend = await lookupMode();
    if (!backend || isStale(attempt)) return false;
    if (backend === "hosted" && !(await reconcileHosted())) return false;
    const generation = generationRef.current;
    const ok = await refreshThreads();
    // A sign-out that started while this session was loading wins: do not
    // re-open a surface it already closed.
    if (ok && !isStale(attempt) && sameGeneration(generation)) {
      changePhase("ready");
      syncEmptyCreateTarget();
      return true;
    }
    return false;
  }, [changePhase, isStale, lookupMode, reconcileHosted, refreshThreads, sameGeneration, syncEmptyCreateTarget]);

  const recoverCurrent = useCallback(async (options?: { resumeHosted: boolean }) => {
    const current = selectionRef.current;
    const attempt = authEpoch.current;
    // A failed initial bridge_backend lookup leaves both mode and generation
    // unknown. A bare list refresh would learn Hosted internally only after it
    // captured that undefined generation, so its own generation gate would
    // discard the result. Re-enter the explicit mode → metadata → list path;
    // one Retry/summon must be enough.
    if (modeRef.current === null) {
      await startSession();
      return;
    }
    if (modeRef.current === "hosted" && !(await reconcileHosted())) return;
    if (current?.threadId && isCurrent(current)) {
      // The list can change in another window even if this stream is healthy.
      // It refreshes navigation metadata only, never the selected projection.
      // A pending lifecycle barrier means the advertised "live" registration
      // has not replayed a contiguous turn, so explicit recovery must reopen
      // once for the gap instead of trusting arm+ack.
      const hasLiveRegistration = current.armed && current.registrationAck &&
        current.catchUpThrough === null;
      await Promise.all([refreshThreads(), hasLiveRegistration ? null : connect(current)]);
    } else {
      const generation = generationRef.current;
      const ok = await refreshThreads();
      if (ok && options?.resumeHosted && !isStale(attempt) &&
          sameGeneration(generation) && phaseRef.current === "signed-out") {
        changePhase("ready");
        syncEmptyCreateTarget();
      }
    }
  }, [changePhase, connect, isCurrent, isStale, reconcileHosted, refreshThreads, sameGeneration,
    startSession, syncEmptyCreateTarget]);

  // The focus notification intentionally reads the current renderer. A
  // button or retained hook callback instead belongs to its original render
  // and cannot refresh or reconnect whichever identity/row replaced it.
  const canRecoverRender = () => actionAuthorityRef.current === actionAuthority;
  const recover = async () => {
    if (canRecoverRender() && selectionRef.current === selection) await recoverCurrent();
  };

  useEffect(() => {
    reconcileRef.current = recoverHosted;
    return () => { reconcileRef.current = null; generationRead.current++; authEpoch.current++; };
  }, [recoverHosted]);

  useEffect(() => {
    void (async () => {
      if (!isTauri()) {
        changePhase("error");
        setFailure({
          status: 0,
          code: "no_bridge",
          message: "The desktop shell is not running.",
          retryable: false,
        });
        return;
      }
      await startSession();
    })();
  }, [changePhase, startSession]);

  useEffect(() => {
    if (!isTauri() || mode !== "hosted") return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const release = async (off: () => void) => {
      try { await off(); } catch { /* The callback is already inert. */ }
    };
    void (async () => {
      try {
        const { listen } = await import("@tauri-apps/api/event");
        if (disposed) return;
        const off = await listen<unknown>("bridge-hosted-session-changed", ({ payload }) => {
          if (disposed || explicitLogout.current) return;
          const hint = parseHostedGenerationReceipt(payload);
          if (!hint || (lastGeneration.current !== undefined && BigInt(hint) <= BigInt(lastGeneration.current))) return;
          clearHostedProjection(false);
          if (!signingIn.current) void recoverHosted();
        });
        if (disposed) void release(off);
        else unlisten = off;
      } catch {
        // A hint is optional; explicit recovery and native admission remain
        // authoritative even if this subscription cannot be registered.
      }
    })();
    return () => {
      disposed = true;
      if (unlisten) void release(unlisten);
    };
  }, [clearHostedProjection, mode, recoverHosted]);

  // One subscription for the whole session; the active thread decides what is
  // applied, so switching threads never needs a re-subscribe.
  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let attempt: { ready: Promise<boolean>; stop: () => void } | null = null;
    const matching = (payload: ChatEvent | StreamState) => {
      const item = selectionRef.current;
      if (!item || item.threadId !== payload.threadId || !canReadProjection()) return null;
      // Same-generation same-ID replay is deduplicated by the independent
      // watermarks. No Hosted frame may borrow the renderer's current stamp.
      if (modeRef.current !== "local" && payload.sessionGeneration !== item.generation) return null;
      // An open proves its registration is live even if a superseded terminal
      // already disarmed the selection; terminal states still require the arm.
      const reopening = "state" in payload && payload.state === "open";
      return item.armed || reopening ? item : null;
    };

    const turnsWithContent = new Set<string>();
    const hasContentForTurn = (turn: string | null) => {
      if (turn === null) return true;
      if (turnsWithContent.has(turn)) return true;
      return messagesRef.current.some((entry) =>
        entry.role === "assistant" && entry.turn_id === turn &&
        (entry.blocks.length > 0 || (entry.sources?.length ?? 0) > 0));
    };
    const isContentEvent = (payload: ChatEvent) => {
      const type = payload.event ?? String(payload.data?.type ?? "");
      if (type === "message_created") {
        const message = payload.data?.message as Message | undefined;
        return Boolean(message && (message.blocks.length > 0 || (message.sources?.length ?? 0) > 0));
      }
      if (type === "token_delta") return Boolean(payload.data?.text);
      return type !== "thread_updated" && type !== "turn_started" && type !== "turn_finished";
    };

    const apply = (payload: ChatEvent) => {
      const item = matching(payload);
      if (!item || item.transcriptCursor === null || item.lifecycleCursor === null) return;
      const seq = payload.id ? Number(payload.id) : null;
      if (seq !== null && (!Number.isSafeInteger(seq) || seq <= 0)) return;
      if (item.catchUpThrough !== null && seq !== null && seq > item.lifecycleCursor + 1) {
        // Replay IDs are per-thread and contiguous. A later event (including
        // one queued by the superseded registration) cannot certify the
        // intervening lifecycle; keep its cursor and the action barrier.
        item.catchUpThrough = Math.max(item.catchUpThrough, seq);
        return;
      }
      const project = seq === null || seq > item.transcriptCursor;
      const lifecycle = seq === null ? item.catchUpThrough === null : seq > item.lifecycleCursor;
      if (!project && !lifecycle) return;
      // Replayed text already in a snapshot still counts as content for the
      // running turn. Otherwise the UI can show a false empty-reply alert.
      if (item.turnId !== null && isContentEvent(payload)) turnsWithContent.add(item.turnId);

      // Blocks (text, tool calls, approvals, artifacts, sources) are projected
      // only beyond the snapshot watermark; lifecycle catch-up may replay
      // additive token deltas the snapshot already includes.
      if (project) {
        if (seq !== null) item.transcriptCursor = seq;
        setMessages((current) => applyEvent(current, payload));
      }
      if (lifecycle && seq !== null) item.lifecycleCursor = seq;

      const type = payload.event ?? String(payload.data?.type ?? "");
      const data = payload.data ?? {};

      if (lifecycle && type === "turn_started") {
        item.busy = true;
        item.turnId = String(data.turn_id ?? "") || null;
        setBusy(true);
        setTurnStatus(null);
        setTurnId(item.turnId);
        if (item.turnId !== null) turnsWithContent.delete(item.turnId);
      } else if (lifecycle && type === "turn_finished") {
        const ended = item.turnId;
        item.busy = false;
        setBusy(false);
        if (!hasContentForTurn(ended)) {
          failTurn(item, "empty_reply", "The reply failed: the server returned no content. Retry the turn.");
        } else {
          setTurnStatus(String(data.message_status ?? data.reason ?? "") || null);
        }
        void refreshThreads(true);
      } else if (lifecycle && type === "thread_updated") {
        void refreshThreads(true);
      }

      if (project && type === "error") {
        setFailure({
          status: 0,
          code: String(data.code ?? "stream_error"),
          message: String(data.message ?? "The turn did not finish."),
          retryable: true,
        });
      }
      confirmReadiness(item);
    };

    const applyState = (payload: StreamState) => {
      const item = matching(payload);
      if (!item) return;
      if (payload.state === "open") {
        // A terminal from a superseded registration may have disarmed us; the
        // open frame is proof that this registration now owns the thread.
        item.armed = true;
        setStreamState("open");
        // The stream failure is over. Leave server errors and sign-out notices.
        setFailure((previous) => previous?.code === "stream_error" ? null : previous);
        return;
      }
      setStreamState(payload.state);
      // Revoke dispatch on a terminal notification, even if it overtakes the
      // open reply. The transcript, watermarks and known Stop remain available.
      item.armed = false;
      item.ready = false;
      item.registrationAck = false;
      item.interrupted = true;
      setSendTarget(null);
      // A lost connection doesn't finish the running turn. Keep Stop visible
      // until a lifecycle update, snapshot or the silence timeout settles it.
      setFailure({
        status: payload.status ?? 0,
        code: "stream_error",
        message: payload.message ?? "The live stream dropped.",
        retryable: true,
      });
    };

    const subscribe = () => {
      let stopped = false;
      const offs: (() => void)[] = [];
      const release = async (off: () => void) => {
        try {
          // Tauri types UnlistenFn as void, but its implementation may reject
          // an async native unregister after dropping the JS callback.
          await off();
        } catch {
          // The stopped callback is already inert; keep cleaning up others.
        }
      };
      const stop = () => {
        stopped = true;
        for (const off of offs.splice(0)) void release(off);
      };
      const ready = (async () => {
        try {
          const { listen } = await import("@tauri-apps/api/event");
          if (stopped) return false;
          const keep = async (pending: Promise<() => void>) => {
            const off = await pending;
            if (stopped) void release(off);
            else offs.push(off);
          };
          await Promise.all([
            keep(listen<ChatEvent>("chat-event", ({ payload }) => { if (!stopped) apply(payload); })),
            keep(listen<StreamState>("chat-stream-state", ({ payload }) => { if (!stopped) applyState(payload); })),
          ]);
          return !stopped;
        } catch {
          stop();
          return false;
        }
      })();
      return { ready, stop };
    };
    attempt = subscribe();
    listenReady.current = async () => {
      if (disposed) return false;
      const current = attempt ?? (attempt = subscribe());
      const ready = await current.ready;
      if (!ready && attempt === current) attempt = null;
      return ready && !disposed;
    };

    return () => {
      disposed = true;
      listenReady.current = null;
      selectionRef.current = null;
      emptyCreateTargetRef.current = null;
      attempt?.stop();
    };
  }, [canReadProjection, confirmReadiness, refreshThreads]);

  const signIn = useCallback(
    async (bearer: string): Promise<boolean> => {
      // The hosted sign-in endpoint does not exist for a local sidecar, and an
      // unknown mode cannot prove it does. This is the UI half of the guard;
      // Rust refuses the command as well.
      if (modeRef.current !== "hosted") {
        // Local gets the fixed refusal. An unknown mode keeps the lookup
        // failure on screen instead of replacing the root cause with an auth
        // message that implies the backend was fine.
        if (modeRef.current === "local") {
          setFailure({
            status: 0,
            code: "auth_unavailable",
            message: "Sign-in is only available in hosted mode.",
            retryable: false,
          });
        }
        return false;
      }
      // A pending logout owns the auth transition until its receipt settles.
      // Refuse without clearing anything, so the dialog keeps the pasted
      // bearer and a cross-session sign-in cannot race the revocation.
      if (signOutPendingRef.current || signingIn.current) return false;
      // Stamp the attempt now, not on success. A logout invoked while this IPC
      // is outstanding makes the result stale whether it resolves or rejects.
      const attempt = ++authEpoch.current;
      const preserveCommitted = canReadProjection();
      const priorGeneration = generationRef.current;
      const priorVerifiedGeneration = lastGeneration.current;
      if (listFlight.current) listDirty.current = true;
      signingIn.current = true;
      publishActionAuthority(null);
      syncEmptyCreateTarget();
      const prior = selectionRef.current;
      if (prior) prior.target = mintSendTarget();
      setSendTarget(null);
      setFailure(null);
      const unverified = { status: 0, code: "invalid_hosted_generation",
        message: "Kelp could not verify the hosted session.", retryable: true };
      let candidate: HostedGeneration | null = null;
      let rejected: unknown = unverified;
      try {
        candidate = parseHostedGenerationReceipt(await bridge.signIn(bearer, "Kelp desktop"), true);
      } catch (error) {
        rejected = error;
      }
      if (authEpoch.current !== attempt) return false;
      // Compare the receipt (or rejected candidate) against the committed
      // native session. Another renderer can win while the reply is queued.
      let check = await readGeneration(attempt);
      while ((check.generation === undefined || generationRead.current !== check.read) && authEpoch.current === attempt) {
        check = await readGeneration(attempt);
      }
      if (authEpoch.current !== attempt) return false;
      const verified = check.generation;
      signingIn.current = false;
      if (candidate !== null && BigInt(candidate) > 0n && candidate === verified &&
          (priorVerifiedGeneration === undefined || BigInt(candidate) > BigInt(priorVerifiedGeneration))) {
        clearHostedProjection(true);
        generationRef.current = candidate;
        lastGeneration.current = candidate;
        explicitLogout.current = false;
        setSignOutNotice(null);
        publishActionAuthority({});
        await refreshThreads();
        return !isStale(attempt) && generationRef.current === candidate;
      }

      if (explicitLogout.current) {
        // A mismatched, malformed or rejected receipt cannot retire the
        // warning or allow cross-window focus/notice to revive this surface.
        fail(rejected);
        return false;
      }
      if (verified !== null && verified !== undefined && preserveCommitted &&
          verified === priorGeneration && sameGeneration(verified)) {
        // The candidate's rejection (including 401) is not a 401 from the
        // still-committed session. Reconcile the selected transcript and
        // drain dirty navigation metadata before publishing new callbacks.
        if (prior?.threadId && isCurrent(prior)) {
          await prior.opening;
          if (isStale(attempt)) return false;
          await connect(prior, true);
          if (listDirty.current) await refreshThreads();
        } else {
          if (prior && selectionRef.current === prior) replaceSelection(null);
          await refreshThreads();
        }
        if (!isStale(attempt) && sameGeneration(verified) && phaseRef.current === "ready") {
          publishActionAuthority({});
          syncEmptyCreateTarget();
          fail(rejected, true);
        }
        return false;
      }
      if (verified === null || verified !== generationRef.current) {
        clearHostedProjection(verified !== null && verified !== undefined && verified !== lastGeneration.current);
        if (verified !== null && verified !== undefined) {
          generationRef.current = verified;
          lastGeneration.current = verified;
          publishActionAuthority({});
          await refreshThreads();
        } else {
          fail(unverified);
        }
      } else {
        fail(rejected);
      }
      return false;
    },
    [canReadProjection, clearHostedProjection, connect, fail, isCurrent, isStale, publishActionAuthority,
      readGeneration, refreshThreads, replaceSelection, sameGeneration, syncEmptyCreateTarget],
  );

  const signOut = useCallback(async (): Promise<boolean> => {
    // Only the hosted backend has a sign-out endpoint. Bail before touching
    // the active chat or its stream: a direct hook call in Local (or an
    // unknown mode) must not tear down state the UI still shows.
    if (modeRef.current !== "hosted") return false;
    // Join only this attempt's pending logout. Once a newer attempt exists, an
    // older revocation promise says nothing about the current session.
    const pending = pendingSignOut.current;
    if (pending && pending.epoch === authEpoch.current) return pending.promise;

    const attempt = ++authEpoch.current;
    // Logout intent is immediate: show the signed-out shell and close the old
    // surface before any receipt exists. The fixed warning is *not* set here;
    // it may only come from the receipt (or from a rejection).
    explicitLogout.current = true;
    listDirty.current = false;
    signingIn.current = false;
    publishActionAuthority(null);
    replaceSelection(null);
    syntheticRef.current.clear();
    threadsRef.current = [];
    setThreads([]);
    changePhase("signed-out");
    signOutPendingRef.current = true;
    setSignOutPending(true);

    const run = (async (): Promise<boolean> => {
      let notice: SignOutNoticeCode | null = null;
      try {
        // Rust already dropped the local session and streams before it made
        // the best-effort remote call; only its exact reply may say so.
        notice = noticeForReceipt(parseSignOutReceipt(await bridge.signOut()));
      } catch {
        // A rejection is no evidence that Rust invalidated anything, and its
        // payload may carry transport detail. Use the fixed weak warning.
        notice = "sign_out_unverified";
      }
      // A newer attempt would already own the surface; do not stamp it.
      if (authEpoch.current === attempt && notice) {
        const raised = notice;
        setSignOutNotice((current) => raiseSignOutNotice(current, raised));
      }
      return true;
    })();
    pendingSignOut.current = { epoch: attempt, promise: run };
    try {
      return await run;
    } finally {
      if (pendingSignOut.current?.promise === run) pendingSignOut.current = null;
      // A stale settlement must not clear a newer attempt's pending flag.
      if (authEpoch.current === attempt) {
        signOutPendingRef.current = false;
        setSignOutPending(false);
      }
    }
  }, [changePhase, publishActionAuthority, replaceSelection]);

  const createChat = useCallback(async () => {
    const attempt = authEpoch.current;
    // Reserve before POST so a stale Send cannot use the previous selection,
    // and a late create result cannot replace a newer user selection.
    const reservation = reserveSelection(null);
    try {
      const { thread } = await createThread(undefined, reservation.generation);
      if (explicitLogout.current || !sameGeneration(reservation.generation)) return null;
      if (!thread?.id) {
        throw { status: 0, code: "invalid_chat_thread", message: "The new chat could not be opened.", retryable: true };
      }
      // A current-account create dirties history even if another selection
      // superseded its reservation; only opening the new thread is fenced.
      void refreshThreads(true);
      if (isStale(attempt) || !isCurrent(reservation)) return null;
      const next = reserveSelection(thread.id);
      return await connect(next);
    } catch (error) {
      if (!generationFailure(error, reservation.generation) && isCurrent(reservation) && !isStale(attempt)) {
        replaceSelection(null);
        fail(error);
      }
      return null;
    }
  }, [connect, fail, generationFailure, isCurrent, isStale, refreshThreads, replaceSelection, reserveSelection, sameGeneration]);

  const newChat = useCallback(() =>
    canWork() && canUseRenderedActions() ? createChat() : Promise.resolve(null),
  [canWork, canUseRenderedActions, createChat]);

  const createFromEmpty = useCallback((target: EmptyCreateTarget) => {
    if (!isCurrentEmptyTarget(target)) return Promise.resolve(null);
    // createChat reserves synchronously before its first await. The reservation
    // consumes this capability even if create fails and the surface is empty again.
    return createChat();
  }, [createChat, isCurrentEmptyTarget]);

  /**
   * Debug scaffolding: fabricate a finished computer card in the open thread.
   * The block never reaches the server, so the transcript cannot later claim
   * the agent touched a machine it never touched. Firing it again refreshes the
   * one debug card instead of stacking a tool row per press.
   */
  const injectComputerCard = useCallback(() => {
    // Debug cards exist only on the hosted backend; a Local sidecar has no
    // Computer viewer for them to point at. The explicit-logout gate also
    // refuses them: a deliberate signed-out surface has no open thread.
    if (modeRef.current !== "hosted" || explicitLogout.current) return false;
    const threadId = selectionRef.current?.threadId;
    if (!threadId) return false;
    injectDebugCard(syntheticRef.current, threadId);
    const remembered = syntheticRef.current.get(threadId) ?? [];
    const rememberedIds = new Set(remembered.map((message) => message.id));
    setMessages((current) => [
      ...current.filter(
        (message) =>
          !rememberedIds.has(message.id) &&
          !message.blocks.some(
            (block) => isToolBlock(block) && block.session?.id === DEBUG_CARD_SESSION,
          ),
      ),
      ...remembered,
    ]);
    return true;
  }, []);

  /** Drop a fabricated card from both the view and the remembered list. */
  const dismissComputerCard = useCallback((callId: string) => {
    const threadId = selectionRef.current?.threadId;
    if (!threadId) return;
    const synthetic = syntheticRef.current.get(threadId) ?? [];
    setMessages((current) => dismissCardMessage(current, synthetic, callId));
  }, []);

  const dispatch = useCallback(async (item: Selection, post: () => Promise<unknown>): Promise<DispatchResult> => {
    if (!isCurrent(item) || !actionAuthorityRef.current || !item.ready ||
        item.catchUpThrough !== null || item.busy || item.pending) return "blocked";
    const attempt = authEpoch.current;
    // React hasn't necessarily committed the previous Enter/click yet.
    item.pending = true;
    setDispatchPending(true);
    try {
      await post();
      // The POST acknowledges delivery, not turn lifecycle. Only a validated
      // snapshot or SSE lifecycle frame can set busy/turnId.
      return isCurrent(item) && !isStale(attempt) ? "accepted" : "blocked";
    } catch (error) {
      if (!generationFailure(error, item.generation) && isCurrent(item) && !isStale(attempt)) fail(error);
      return "failed";
    } finally {
      item.pending = false;
      if (selectionRef.current === item) setDispatchPending(false);
    }
  }, [fail, generationFailure, isCurrent, isStale]);

  const send = useCallback(async (target: SendTarget | null, text: string): Promise<DispatchResult> => {
    const item = selectionRef.current;
    const threadId = item?.threadId;
    const trimmed = text.trim();
    if (!threadId || !trimmed || item.target !== target) return "blocked";
    return dispatch(item, () => sendTurn(threadId, trimmed, clientTurnId(), item.generation));
  }, [dispatch]);

  const stop = useCallback(async () => {
    if (!canUseRenderedActions() || !selection || !isCurrent(selection) || !turnId ||
        selection.turnId !== turnId || !selection.busy || selection.catchUpThrough !== null) return;
    const attempt = authEpoch.current;
    try {
      await stopTurn(turnId, selection.generation);
    } catch (error) {
      if (!generationFailure(error, selection.generation) &&
          !isStale(attempt) && isCurrent(selection) && selection.turnId === turnId) fail(error);
    }
  }, [canUseRenderedActions, fail, generationFailure, isCurrent, isStale, selection, turnId]);

  const retry = useCallback(async (targetTurnId?: string) => {
    const id = targetTurnId ?? turnId;
    if (!canUseRenderedActions() || !selection || !id) return;
    if (targetTurnId === undefined && selection.turnId !== turnId) return;
    return dispatch(selection, () => retryTurn(id, selection.generation));
  }, [canUseRenderedActions, dispatch, selection, turnId]);

  const decide = useCallback(
    async (approvalId: string, decision: "approve" | "deny", note?: string) => {
      // Approvals are a hosted workflow; the Local sidecar denies them itself,
      // so deciding one from a stale card must not reach the bridge. The
      // explicit-logout gate also refuses them: the card belongs to a session
      // the owner deliberately left.
      if (modeRef.current !== "hosted" || !selection?.threadId ||
          !isCurrent(selection) || !canUseRenderedActions() || selection.catchUpThrough !== null) return;
      const attempt = authEpoch.current;
      try {
        await decideApproval(approvalId, decision, note, selection.generation);
      } catch (error) {
        if (generationFailure(error, selection.generation) || isStale(attempt) || !isCurrent(selection)) return;
        fail(error);
      }
    },
    [canUseRenderedActions, fail, generationFailure, isCurrent, isStale, selection],
  );

  const activeId = selection?.threadId ?? null;
  return {
    phase,
    mode,
    failure,
    signOutNotice,
    signOutPending,
    threads,
    activeId,
    creating: Boolean(selection && !activeId),
    emptyCreateTarget,
    isCurrentEmptyTarget,
    createFromEmpty,
    actionsBlocked: actionAuthority === null,
    sendTarget,
    dispatchPending,
    isCurrentTarget,
    activeThread: threads.find((thread) => thread.id === activeId) ?? null,
    messages,
    streamState,
    needsReconnect: Boolean(activeId && !sendTarget && (streamState === "error" || streamState === "closed")),
    busy,
    lifecyclePending,
    turnId,
    turnStatus,
    lastMessageText: (message: Message) => messageText(message),
    startSession: () => canRecoverRender() ? startSession() : Promise.resolve(false),
    signIn,
    signOut,
    newChat,
    openThread,
    send,
    stop,
    retry,
    decide,
    refreshThreads: (invalidated?: boolean) => canRecoverRender() ? refreshThreads(invalidated) : Promise.resolve(false),
    recover,
    recoverOnFocus: recoverCurrent,
    injectComputerCard,
    dismissComputerCard,
  };
}

// An acknowledgement owns only the draft revision and selection submitted,
// never later typing (even a change back to identical text) or another chat.
export function useChatDraft({ send, isCurrentTarget, createFromEmpty, isCurrentEmptyTarget }: Pick<
  ReturnType<typeof useChat>, "send" | "isCurrentTarget" | "createFromEmpty" | "isCurrentEmptyTarget"
>) {
  const [draft, setDraftState] = useState({ text: "" });
  const draftRef = useRef(draft);
  const submitting = useRef<{ target: SendTarget | null; emptyTarget: EmptyCreateTarget | null } | null>(null);
  const setDraft = (text: string) => {
    const next = { text };
    draftRef.current = next;
    setDraftState(next);
  };
  const submitDraft = async (
    target: SendTarget | null,
    emptyTarget: EmptyCreateTarget | null = null,
  ) => {
    const prior = submitting.current;
    if (draftRef.current !== draft || !draft.text.trim() ||
        (target ? !isCurrentTarget(target) : !isCurrentEmptyTarget(emptyTarget)) ||
        (prior && (target ? prior.target === target : prior.emptyTarget === emptyTarget))) return;
    const flight = { target, emptyTarget };
    submitting.current = flight;
    try {
      // The empty overlay submission uses only its own creation result.
      // Never read an ambient/current target after the await.
      const selected = target ?? (emptyTarget && await createFromEmpty(emptyTarget));
      if (!selected || submitting.current !== flight) return;
      flight.target = selected;
      if (await send(selected, draft.text) === "accepted" && submitting.current === flight &&
          draftRef.current === draft && isCurrentTarget(selected)) {
        setDraft("");
      }
    } finally {
      if (submitting.current === flight) submitting.current = null;
    }
  };
  return { draft: draft.text, setDraft, submitDraft };
}
