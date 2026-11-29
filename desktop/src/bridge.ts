// Thin wrapper over the Rust bridge. The webview never talks to the server
// directly — see docs/DESKTOP_API_BRIDGE_PLAN.md for why (no CORS, and the
// server's CSRF gate rejects a tauri:// origin).

import { isTauri } from "./tauri";

export const NO_BRIDGE: ApiFailure = {
  status: 0,
  code: "no_bridge",
  message: "The desktop shell is not running.",
  retryable: false,
};

export interface ApiFailure {
  status: number;
  code: string;
  message: string;
  retryable: boolean;
}

/**
 * Which backend the Rust bridge is attached to. Rust is the only authority:
 * `bridge_backend` answers with one of these two literals, and the webview
 * never infers the mode from a URL, a failed request, or a build flag.
 *
 * - `"hosted"` — the normal remote Kelp server; the bearer sign-in flow and
 *   the Computer viewer are available.
 * - `"local"` — an explicit Local developer sidecar on loopback. It has no
 *   hosted session API and no Computer viewer.
 */
export type BackendMode = "hosted" | "local";

/**
 * Accept only the two literals the bridge contract defines. Anything else —
 * an empty string, an unknown mode name, a null from an older shell — is
 * "unknown", never silently treated as hosted.
 */
export function parseBackendMode(value: unknown): BackendMode | null {
  return value === "hosted" || value === "local" ? value : null;
}

/**
 * The Hosted sign-out receipt. Rust invalidates its local session and drains
 * every stream before it makes one best-effort `DELETE /api/auth/session`, so
 * the reply separates three outcomes:
 *
 * - `"confirmed"` — the server returned the exact bounded acknowledgement for
 *   the session Rust had just dropped.
 * - `"not_needed"` — no committed session existed, so no remote call was made.
 * - `"unconfirmed"` — a session was dropped locally but no acknowledgement was
 *   obtained; the previous remote session may still be live.
 *
 * A rejected IPC call, a missing reply, and any malformed or incoherent object
 * are none of these: the renderer then cannot claim even the local teardown.
 */
export type SignOutRevocation = "confirmed" | "unconfirmed" | "not_needed";

export interface SignOutReceipt {
  ok: true;
  revoked: 0 | 1;
  revocation: SignOutRevocation;
}

/**
 * Accept only a coherent receipt. `revoked` may only count a revocation the
 * server acknowledged, so `"unconfirmed"` and `"not_needed"` must carry zero;
 * any other pairing is an unusable reply, never a quiet success. Unknown extra
 * keys are ignored: they cannot change which outcome the three contract fields
 * report.
 */
export function parseSignOutReceipt(value: unknown): SignOutReceipt | null {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return null;
  const receipt = value as Record<string, unknown>;
  if (receipt.ok !== true) return null;
  const revocation = receipt.revocation;
  if (
    revocation !== "confirmed" &&
    revocation !== "unconfirmed" &&
    revocation !== "not_needed"
  ) {
    return null;
  }
  const revoked = receipt.revoked;
  if (revoked !== 0 && revoked !== 1) return null;
  if (revocation !== "confirmed" && revoked !== 0) return null;
  return { ok: true, revoked, revocation };
}

export interface Thread {
  id: string;
  title: string;
  title_source?: string;
  updated_at: string;
  created_at?: string;
  message_count?: number;
}

export interface Block {
  type: string;
  text?: string;
  [key: string]: unknown;
}

/** A citation chip. Stored on the message, not inside a block. */
export interface Source {
  kind?: string;
  tool?: string;
  title?: string;
  url?: string;
  status?: string;
  [key: string]: unknown;
}

export interface Message {
  id: string;
  role: "user" | "assistant";
  status?: string;
  turn_id?: string;
  superseded_by?: string | null;
  blocks: Block[];
  sources?: Source[];
  sources_total?: number;
}

/** One pending (or settled) human-approval card for a mutating tool call. */
export interface Approval {
  id: string;
  tool: string;
  skill?: string;
  title: string;
  rationale?: string;
  summary?: string;
  effects?: string[];
  scopes?: Record<string, string[]>;
  command?: string[] | null;
  status: "pending" | "approved" | "denied" | "expired" | "consumed" | string;
  thread_id?: string;
  turn_id?: string | null;
  call_id?: string | null;
  requested_at?: string;
  expires_at?: string;
  ttl_seconds?: number;
  single_use?: boolean;
  decided_at?: string | null;
  [key: string]: unknown;
}

export interface Snapshot {
  ok: boolean;
  thread: Thread;
  messages: Message[];
  last_seq: number;
  has_more: boolean;
}

export interface ChatEvent {
  threadId: string;
  id: string | null;
  event: string | null;
  data: Record<string, unknown>;
}

export interface StreamState {
  threadId: string;
  state: "open" | "closed" | "error";
  message?: string;
  status?: number;
}

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!isTauri()) throw NO_BRIDGE;
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke<T>(command, args);
}

export const bridge = {
  // Mode metadata only: Rust returns the literal "hosted" or "local". The
  // local URL/port and any credential stay inside the Rust sidecar.
  backendMode: () => call<unknown>("bridge_backend"),

  serverUrl: () => call<string>("bridge_server_url"),

  signIn: (bearer: string, deviceLabel: string) =>
    call<{ ok: boolean }>("bridge_sign_in", { bearer, deviceLabel }),

  signOut: () => call<unknown>("bridge_sign_out"),

  api: <T>(method: string, path: string, body?: unknown) =>
    call<T>("bridge_api", { method, path, body }),

  openStream: (threadId: string, after: number) =>
    call<void>("bridge_open_stream", { threadId, after }),

  closeStream: (threadId: string) =>
    call<void>("bridge_close_stream", { threadId }),
};

/** Concatenate the text blocks of a message. Tool and attachment blocks are
 *  ignored until the UI learns to render them. */
export function messageText(message: Message): string {
  return message.blocks
    .filter((block) => block.type === "text")
    .map((block) => block.text ?? "")
    .join("");
}

export async function listThreads(limit = 50): Promise<Thread[]> {
  const data = await bridge.api<{ threads: Thread[] }>(
    "GET",
    `/api/threads?limit=${limit}`,
  );
  return data.threads ?? [];
}

export function createThread(title?: string): Promise<{ thread: Thread }> {
  return bridge.api("POST", "/api/threads", title ? { title } : {});
}

export function getThread(threadId: string): Promise<Snapshot> {
  return bridge.api("GET", `/api/threads/${threadId}`);
}

export function sendTurn(threadId: string, text: string, clientTurnId: string) {
  return bridge.api<{ turn_id: string }>(
    "POST",
    `/api/threads/${threadId}/turns`,
    { client_turn_id: clientTurnId, text },
  );
}

export function stopTurn(turnId: string) {
  return bridge.api("POST", `/api/turns/${turnId}/stop`);
}

export function retryTurn(turnId: string) {
  return bridge.api<{ turn_id: string }>("POST", `/api/turns/${turnId}/retry`);
}

/** One-tap decision. Server enforces single-use, TTL, and idempotent replay. */
export function decideApproval(
  approvalId: string,
  decision: "approve" | "deny",
  note?: string,
) {
  return bridge.api("POST", `/api/approvals/${approvalId}/decision`, {
    decision,
    ...(note ? { note } : {}),
  });
}
