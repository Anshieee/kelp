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
  parseSignOutReceipt,
  retryTurn,
  sendTurn,
  stopTurn,
  type ApiFailure,
  type BackendMode,
  type ChatEvent,
  type Message,
  type SignOutReceipt,
  type StreamState,
  type Thread,
} from "./bridge";
import { DEBUG_CARD_SESSION, applyEvent, dismissCardMessage, injectDebugCard, isToolBlock, withSyntheticCards } from "./chatEvents";
import { isTauri } from "./tauri";

export type Phase = "loading" | "signed-out" | "ready" | "error";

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
  const [activeId, setActiveId] = useState<string | null>(null);
  const [messages, setMessages] = useState<Message[]>([]);
  const [streamState, setStreamState] = useState<string>("closed");
  const [busy, setBusy] = useState(false);
  const [turnId, setTurnId] = useState<string | null>(null);
  const [turnStatus, setTurnStatus] = useState<string | null>(null);

  const activeRef = useRef<string | null>(null);
  const lastSeq = useRef(0);
  // Mirror of `mode` for callbacks that must not read a stale render. Every
  // chat action checks it before issuing IPC, so a programmatic caller cannot
  // run ahead of the explicit lookup the UI depends on.
  const modeRef = useRef<BackendMode | null>(null);
  // Attempt order for explicit auth transitions, stamped at invocation. A
  // newer sign-out makes an older sign-in result stale whether it succeeds or
  // fails, so a late IPC answer cannot clear a warning or reopen the UI.
  const authEpoch = useRef(0);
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
  // Fabricated computer cards, per thread: scaffolding for the debug trigger
  // until the backend emits `surface: "computer"`. They never reach chat.db,
  // and they are re-injected on return because the transcript is the wrong
  // place for them to survive. Cleared on sign-out and on reload.
  const syntheticRef = useRef<Map<string, Message[]>>(new Map());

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
        setPhase("error");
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
      setPhase("error");
      return null;
    }
  }, []);

  const fail = useCallback((error: unknown) => {
    const api = error as ApiFailure;
    // A 401 means "signed out" only on the hosted server, and only after the
    // mode lookup confirmed it. Local and unknown modes never prompt for a
    // bearer, so their 401s surface as an ordinary failure instead.
    if (api?.status === 401 && modeRef.current === "hosted") {
      setPhase("signed-out");
      return;
    }
    setFailure(
      api?.message
        ? api
        : { status: 0, code: "unknown", message: "Something went wrong.", retryable: true },
    );
    // A transport failure means the server is unreachable, not that the UI is
    // still loading: show the error instead of a spinner forever.
    setPhase((current) => (current === "ready" ? current : "error"));
  }, []);

  const refreshThreads = useCallback(async (): Promise<boolean> => {
    // An explicit logout owns the signed-out surface until a new sign-in is
    // accepted; a list read (including one driven by a delayed chat event)
    // must not repopulate it.
    if (explicitLogout.current) return false;
    const attempt = authEpoch.current;
    // Retry after a failed/unknown lookup re-asks Rust first: no chat request
    // may run before the mode is known.
    if (!modeRef.current && !(await lookupMode())) return false;
    if (isStale(attempt)) return false;
    try {
      const next = await listThreads();
      // A logout (or a newer auth attempt) that landed while the list was in
      // flight wins: the old session's rows must not reappear.
      if (isStale(attempt)) return false;
      setThreads(next);
      // A refresh that worked retires the failure that the Retry button would
      // have retried; otherwise one flaky startup call leaves a permanent
      // "Something went wrong" banner over a perfectly working session. It
      // also finishes a stalled startup, but it never skips a hosted sign-in:
      // signed-out stays signed-out until the explicit sign-in path restarts
      // the session.
      setFailure(null);
      setPhase((current) => (current === "loading" || current === "error" ? "ready" : current));
      return true;
    } catch (error) {
      if (isStale(attempt)) return false;
      fail(error);
      return false;
    }
  }, [fail, isStale, lookupMode]);

  const openThread = useCallback(
    async (threadId: string) => {
      // No speculative chat IPC before the mode lookup has answered, and none
      // at all while a deliberate logout is in force.
      if (!modeRef.current || explicitLogout.current) return;
      const attempt = authEpoch.current;
      if (activeRef.current) void bridge.closeStream(activeRef.current);
      activeRef.current = threadId;
      setActiveId(threadId);
      setMessages([]);
      setBusy(false);
      setTurnId(null);
      setTurnStatus(null);
      lastSeq.current = 0;

      try {
        const snapshot = await getThread(threadId);
        // The snapshot may resolve after a logout was requested. Showing it or
        // opening a stream would let the renderer rehydrate, and the stream
        // would be authenticated by whatever cookies Rust still holds.
        if (isStale(attempt)) return;
        setMessages(withSyntheticCards([...(snapshot.messages ?? [])], syntheticRef.current.get(threadId) ?? []));
        setFailure(null);
        lastSeq.current = snapshot.last_seq ?? 0;
        await bridge.openStream(threadId, lastSeq.current);
      } catch (error) {
        if (isStale(attempt)) return;
        fail(error);
      }
    },
    [fail, isStale],
  );

  const startSession = useCallback(async (): Promise<boolean> => {
    // Explicit lookup before any chat call (reused once confirmed); `fail` has
    // already chosen signed-out or error, and only a successful load may move
    // the UI to ready.
    const attempt = authEpoch.current;
    if (!(await lookupMode())) return false;
    const ok = await refreshThreads();
    // A sign-out that started while this session was loading wins: do not
    // re-open a surface it already closed.
    if (ok && !isStale(attempt)) setPhase("ready");
    return ok;
  }, [isStale, lookupMode, refreshThreads]);

  useEffect(() => {
    void (async () => {
      if (!isTauri()) {
        setPhase("error");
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
  }, [startSession]);

  // One subscription for the whole session; the active thread decides what is
  // applied, so switching threads never needs a re-subscribe.
  useEffect(() => {
    if (!isTauri()) return;
    let off: (() => void) | undefined;

    const apply = (payload: ChatEvent) => {
      // A deliberate logout freezes the surface even if an old subscription
      // frame was already queued.
      if (explicitLogout.current) return;
      if (payload.threadId !== activeRef.current) return;

      const seq = payload.id ? Number(payload.id) : 0;
      if (seq && seq <= lastSeq.current) return;
      if (seq) lastSeq.current = seq;

      // Blocks (text, tool calls, approvals, artifacts, sources) are projected
      // purely; turn and thread state are this hook's job. A no-op event
      // returns the same array so React skips the render.
      setMessages((current) => applyEvent(current, payload));

      const type = payload.event ?? String(payload.data?.type ?? "");
      const data = payload.data ?? {};

      if (type === "turn_started") {
        setBusy(true);
        setTurnStatus(null);
        setTurnId(String(data.turn_id ?? "") || null);
        return;
      }

      if (type === "turn_finished") {
        setBusy(false);
        setTurnStatus(String(data.message_status ?? data.reason ?? "") || null);
        void refreshThreads();
        return;
      }

      if (type === "thread_updated") {
        void refreshThreads();
        return;
      }

      if (type === "error") {
        setFailure({
          status: 0,
          code: String(data.code ?? "stream_error"),
          message: String(data.message ?? "The turn did not finish."),
          retryable: true,
        });
      }
    };

    void (async () => {
      const { listen } = await import("@tauri-apps/api/event");
      const stopEvent = await listen<ChatEvent>("chat-event", (event) => apply(event.payload));
      const stopState = await listen<StreamState>("chat-stream-state", (event) => {
        // A late "open" (or an error) from the old session must not revive the
        // signed-out surface while the explicit logout gate is up.
        if (explicitLogout.current) return;
        setStreamState(event.payload.state);
        if (event.payload.state === "error") {
          setFailure({
            status: event.payload.status ?? 0,
            code: "stream_error",
            message: event.payload.message ?? "The live stream dropped.",
            retryable: true,
          });
        }
      });
      off = () => {
        stopEvent();
        stopState();
      };
    })();

    return () => off?.();
  }, [refreshThreads]);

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
      if (signOutPendingRef.current) return false;
      // Stamp the attempt now, not on success. A logout invoked while this IPC
      // is outstanding makes the result stale whether it resolves or rejects.
      const attempt = ++authEpoch.current;
      setFailure(null);
      try {
        await bridge.signIn(bearer, "Kelp desktop");
      } catch (error) {
        if (authEpoch.current !== attempt) return false;
        fail(error);
        return false;
      }
      // Superseded by a newer logout: it wins, and neither the session nor the
      // old sign-out warning may change. This is not a claim that the new
      // bearer revoked anything remotely.
      if (authEpoch.current !== attempt) return false;
      // Accepted: this session replaces the one the renderer was holding, so a
      // warning about that session is retired here and the explicit-logout
      // gate opens for the new session's reads and actions.
      explicitLogout.current = false;
      setSignOutNotice(null);
      await startSession();
      return true;
    },
    [fail, startSession],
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
    if (activeRef.current) void bridge.closeStream(activeRef.current);
    activeRef.current = null;
    syntheticRef.current.clear();
    setActiveId(null);
    setMessages([]);
    setThreads([]);
    setStreamState("closed");
    setBusy(false);
    setTurnId(null);
    setTurnStatus(null);
    setPhase("signed-out");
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
  }, []);

  const newChat = useCallback(async () => {
    // Creating a thread mutates server state, so it may not run on a guess,
    // and not while a deliberate logout is in force.
    if (!modeRef.current || explicitLogout.current) return;
    const attempt = authEpoch.current;
    try {
      const { thread } = await createThread();
      if (isStale(attempt)) return;
      await refreshThreads();
      await openThread(thread.id);
    } catch (error) {
      if (isStale(attempt)) return;
      fail(error);
    }
  }, [fail, isStale, openThread, refreshThreads]);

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
    const threadId = activeRef.current;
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
    const threadId = activeRef.current;
    if (!threadId) return;
    const synthetic = syntheticRef.current.get(threadId) ?? [];
    setMessages((current) => dismissCardMessage(current, synthetic, callId));
  }, []);

  const send = useCallback(
    async (text: string) => {
      if (!modeRef.current || explicitLogout.current) return;
      const threadId = activeRef.current;
      const trimmed = text.trim();
      if (!threadId || !trimmed) return;
      const attempt = authEpoch.current;
      try {
        await sendTurn(threadId, trimmed, clientTurnId());
      } catch (error) {
        if (isStale(attempt)) return;
        fail(error);
      }
    },
    [fail, isStale],
  );

  const stop = useCallback(async () => {
    if (!modeRef.current || explicitLogout.current || !turnId) return;
    const attempt = authEpoch.current;
    try {
      await stopTurn(turnId);
    } catch (error) {
      if (isStale(attempt)) return;
      fail(error);
    }
  }, [fail, isStale, turnId]);

  const retry = useCallback(async () => {
    if (!modeRef.current || explicitLogout.current || !turnId) return;
    const attempt = authEpoch.current;
    try {
      const { turn_id } = await retryTurn(turnId);
      if (isStale(attempt)) return;
      setTurnId(turn_id);
      setBusy(true);
      setTurnStatus(null);
    } catch (error) {
      if (isStale(attempt)) return;
      fail(error);
    }
  }, [fail, isStale, turnId]);

  const decide = useCallback(
    async (approvalId: string, decision: "approve" | "deny", note?: string) => {
      // Approvals are a hosted workflow; the Local sidecar denies them itself,
      // so deciding one from a stale card must not reach the bridge. The
      // explicit-logout gate also refuses them: the card belongs to a session
      // the owner deliberately left.
      if (modeRef.current !== "hosted" || explicitLogout.current) return;
      const attempt = authEpoch.current;
      try {
        await decideApproval(approvalId, decision, note);
      } catch (error) {
        if (isStale(attempt)) return;
        fail(error);
      }
    },
    [fail, isStale],
  );

  return {
    phase,
    mode,
    failure,
    signOutNotice,
    signOutPending,
    threads,
    activeId,
    activeThread: threads.find((thread) => thread.id === activeId) ?? null,
    messages,
    streamState,
    busy,
    turnId,
    turnStatus,
    lastMessageText: (message: Message) => messageText(message),
    startSession,
    signIn,
    signOut,
    newChat,
    openThread,
    send,
    stop,
    retry,
    decide,
    refreshThreads,
    injectComputerCard,
    dismissComputerCard,
  };
}
