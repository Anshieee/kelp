import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  Alert,
  Box,
  Button,
  CircularProgress,
  Dialog,
  DialogActions,
  DialogContent,
  DialogContentText,
  DialogTitle,
  IconButton,
  InputBase,
  Stack,
  Tab,
  Tabs,
  TextField,
  Tooltip,
} from "@mui/material";
import AddRoundedIcon from "@mui/icons-material/AddRounded";
import AlternateEmailRoundedIcon from "@mui/icons-material/AlternateEmailRounded";
import ArticleRoundedIcon from "@mui/icons-material/ArticleRounded";
import ArrowOutwardRoundedIcon from "@mui/icons-material/ArrowOutwardRounded";
import CalendarTodayRoundedIcon from "@mui/icons-material/CalendarTodayRounded";
import ChatBubbleOutlineRoundedIcon from "@mui/icons-material/ChatBubbleOutlineRounded";
import CheckCircleOutlineRoundedIcon from "@mui/icons-material/CheckCircleOutlineRounded";
import FolderOpenRoundedIcon from "@mui/icons-material/FolderOpenRounded";
import ReceiptLongRoundedIcon from "@mui/icons-material/ReceiptLongRounded";
import WavesRoundedIcon from "@mui/icons-material/WavesRounded";
import ArrowUpwardRoundedIcon from "@mui/icons-material/ArrowUpwardRounded";
import AttachFileRoundedIcon from "@mui/icons-material/AttachFileRounded";
import DarkModeRoundedIcon from "@mui/icons-material/DarkModeRounded";
import LightModeRoundedIcon from "@mui/icons-material/LightModeRounded";
import MicRoundedIcon from "@mui/icons-material/MicRounded";
import MoreHorizRoundedIcon from "@mui/icons-material/MoreHorizRounded";
import ReplayRoundedIcon from "@mui/icons-material/ReplayRounded";
import ScreenshotMonitorRoundedIcon from "@mui/icons-material/ScreenshotMonitorRounded";
import SearchRoundedIcon from "@mui/icons-material/SearchRounded";
import SettingsRoundedIcon from "@mui/icons-material/SettingsRounded";
import StopRoundedIcon from "@mui/icons-material/StopRounded";
import TuneRoundedIcon from "@mui/icons-material/TuneRounded";

import { MessageBody, MessagePlaceholder, type ComputerCardHost } from "./Blocks";
import ComputerPane from "./ComputerPane";
import { computerCardAnchors } from "./chatEvents";
import { buttonStatusLabel } from "./computerViewer";
import { type Message } from "./bridge";
import { useChat, useChatDraft, type SignOutNoticeCode } from "./useChat";
import { useKelpTheme } from "./ThemeShell";
import { useViewer } from "./useViewer";

const SUGGESTIONS = [
  { icon: AlternateEmailRoundedIcon, label: "Sort my inbox", detail: "Show me what needs a reply", prompt: "Sort my inbox and show me what needs a reply" },
  { icon: ArticleRoundedIcon, label: "Brief a report", detail: "Turn it into one page", prompt: "Turn this report into a one-page brief" },
  { icon: ReceiptLongRoundedIcon, label: "Chase an invoice", detail: "Follow up politely", prompt: "Follow up on an unpaid invoice, politely" },
  { icon: CalendarTodayRoundedIcon, label: "Plan my week", detail: "Around three deadlines", prompt: "Plan my week around three deadlines" },
];

// Fixed copy for the two Hosted sign-out warnings. The bridge never supplies
// this text, so no IPC error, server body, or credential detail can reach it.
// The copy also stays distinct from a sign-in failure, which keeps the
// existing error alert below the bearer field.
const SIGN_OUT_NOTICE: Record<SignOutNoticeCode, string> = {
  revocation_unconfirmed:
    "Signed out on this device, but Kelp could not confirm the remote session was revoked. That session may still be active; signing in again does not revoke it.",
  sign_out_unverified:
    "Kelp could not confirm this sign-out completed. Treat the previous session as still active; signing in again does not revoke it.",
};

function relativeAge(iso?: string): string {
  if (!iso) return "";
  const diff = Date.now() - new Date(iso).getTime();
  if (!Number.isFinite(diff) || diff < 0) return "";
  const minutes = Math.floor(diff / 60000);
  if (minutes < 60) return minutes <= 1 ? "now" : `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h`;
  return `${Math.floor(hours / 24)}d`;
}

/** A finished assistant row with no usable content is a failed reply. */
function isFailedReply(message: Message): boolean {
  return (
    message.role === "assistant" &&
    !message.superseded_by &&
    message.status !== "streaming" &&
    message.status !== "pending" &&
    (message.status === "error" ||
      (message.blocks.length === 0 && (message.sources?.length ?? 0) === 0))
  );
}

/** Clock time for a message row; older snapshots simply omit the field. */
function messageTime(message: Message): string {
  const created = (message as Message & { created_at?: string }).created_at;
  if (!created) return "";
  const date = new Date(created);
  if (Number.isNaN(date.getTime())) return "";
  return date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

export default function App() {
  const chat = useChat();
  const { mode, toggle } = useKelpTheme();
  // Rust is the authority on the mode; null while looking up and after an
  // unusable answer. Only a confirmed hosted backend gets auth and the viewer.
  const hosted = chat.mode === "hosted";
  const localMode = chat.mode === "local";
  const viewer = useViewer({ enabled: chat.phase === "ready" && hosted });
  const { draft, setDraft, submitDraft } = useChatDraft(chat);
  const [bearer, setBearer] = useState("");
  const [askSignIn, setAskSignIn] = useState(false);
  // The Computer panel is a toggle on top of an always-mounted viewer: closing
  // it hides the surface but keeps the RFB session, WebSocket, and framebuffer
  // warm in the background. Derive the visible flag from `hosted` so a stale
  // toggle can never hide both the chat surface and the unmounted pane.
  const [computerPanelOpen, setComputerPanelOpen] = useState(false);
  const computerOpen = hosted && computerPanelOpen;
  const [threadFilter, setThreadFilter] = useState("");
  const [retriedTurns, setRetriedTurns] = useState<Set<string>>(() => new Set());
  const searchRef = useRef<HTMLInputElement | null>(null);

  const selectedThreadRef = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => {
    selectedThreadRef.current?.scrollIntoView({ block: "nearest" });
  }, [chat.activeId]);

  useEffect(() => {
    const focusSearch = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && !event.shiftKey && event.key.toLowerCase() === "k") {
        event.preventDefault();
        searchRef.current?.focus();
      }
    };
    window.addEventListener("keydown", focusSearch);
    return () => window.removeEventListener("keydown", focusSearch);
  }, []);

  const visibleThreads = useMemo(() => {
    const query = threadFilter.trim().toLowerCase();
    if (!query) return chat.threads;
    return chat.threads.filter((thread) =>
      (thread.title || "Untitled").toLowerCase().includes(query));
  }, [chat.threads, threadFilter]);
  // A settled conversation has no turn running. Only the selected thread can
  // be running, so at most one is subtracted from the listed conversations.
  const settledCount = Math.max(0, chat.threads.length - (chat.busy ? 1 : 0));

  // Only the newest reply can be retried. If it succeeded, older failures stay
  // historical and buttonless; server-side retry also only accepts the latest
  // turn.
  const retryTurnId = useMemo(() => {
    for (let index = chat.messages.length - 1; index >= 0; index -= 1) {
      const message = chat.messages[index];
      if (message.role !== "assistant" || message.superseded_by) continue;
      return isFailedReply(message) ? message.turn_id ?? null : null;
    }
    return null;
  }, [chat.messages]);

  // One card per session, anchored to the first call that mentioned it.
  const cardAnchors = useMemo(() => computerCardAnchors(chat.messages), [chat.messages]);
  const computerCards = useMemo<ComputerCardHost | undefined>(
    () =>
      hosted
        ? {
            viewer: {
              status: viewer.status,
              activeSessionId: viewer.activeSessionId,
              hostRef: viewer.hostRef,
              openSessionUrl: viewer.openSessionUrl,
            },
            anchors: cardAnchors,
            onOpen: () => setComputerPanelOpen(true),
            onDismiss: chat.dismissComputerCard,
          }
        : undefined,
    [hosted, viewer.status, viewer.activeSessionId, viewer.hostRef, viewer.openSessionUrl, cardAnchors, chat.dismissComputerCard],
  );

  // Debug scaffold: fabricate a computer card so the inline preview can be
  // exercised before the backend emits `surface: "computer"`. Gated out of
  // production, and out of Local/unknown modes so a sidecar fixture can never
  // drive the desktop/VNC viewer. The block it injects never reaches the server.
  const chatRef = useRef(chat);
  chatRef.current = chat;
  useEffect(() => {
    if (!import.meta.env.DEV) return;
    if (chat.mode !== "hosted") return;
    let disposed = false;
    let stop: (() => void) | undefined;
    const fire = async () => {
      const current = chatRef.current;
      if (current.mode !== "hosted") return;
      if (current.phase !== "ready") return;
      if (!current.activeId) await current.newChat();
      current.injectComputerCard();
    };
    const onKey = (event: KeyboardEvent) => {
      const combo = (event.metaKey || event.ctrlKey) && event.shiftKey;
      if (combo && event.key.toLowerCase() === "k") {
        event.preventDefault();
        void fire();
      }
    };
    window.addEventListener("keydown", onKey);
    void (async () => {
      try {
        const { listen } = await import("@tauri-apps/api/event");
        const off = await listen("debug-computer-card", () => void fire());
        // StrictMode mounts twice: a registration that resolves after cleanup
        // must unregister itself, or one event fires the handler twice.
        if (disposed) off();
        else stop = off;
      } catch {
        /* plain browser: there is no command bridge to listen on */
      }
    })();
    return () => {
      disposed = true;
      window.removeEventListener("keydown", onKey);
      stop?.();
    };
  }, [chat.mode]);

  useEffect(() => {
    if (chat.phase !== "ready" && !(hosted && chat.phase === "signed-out")) return;
    // The full app never resumes a signed-out Hosted surface merely because a
    // same-generation list read succeeded after a 401. A verified generation
    // change still clears the projection and reaches ready through the normal
    // loading path; Overlay keeps its explicit summon/resume behavior.
    const onFocus = () => void chat.recoverOnFocus({ resumeHosted: false });
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [chat.phase, chat.recoverOnFocus, hosted]);

  const canSend = chat.phase === "ready" && !chat.actionsBlocked && Boolean(chat.sendTarget && draft.trim()) &&
    !chat.busy && !chat.dispatchPending;
  const transcriptRef = useRef<HTMLDivElement>(null);
  const followingReply = useRef(false);
  useLayoutEffect(() => {
    followingReply.current = false;
    if (transcriptRef.current) transcriptRef.current.scrollTop = 0;
  }, [chat.activeId]);
  useLayoutEffect(() => {
    const pane = transcriptRef.current;
    if (pane && followingReply.current) pane.scrollTop = pane.scrollHeight;
  }, [chat.messages]);
  const submit = () => {
    if (!canSend) return;
    followingReply.current = true;
    void submitDraft(chat.sendTarget);
  };
  const retryMessage = (targetTurnId: string) => {
    // Hide the affordance as soon as the retry is accepted; the old message is
    // superseded server-side. A refused retry puts it back.
    setRetriedTurns((current) => new Set(current).add(targetTurnId));
    void chat.retry(targetTurnId).then((result) => {
      if (result === "accepted") return;
      setRetriedTurns((current) => {
        const next = new Set(current);
        next.delete(targetTurnId);
        return next;
      });
    });
  };
  // While a Hosted sign-out receipt is outstanding the dialog keeps the
  // pasted bearer: a new sign-in is refused until the revocation settles, and
  // refusing without clearing lets the owner retry the same paste.
  const signInBlocked = chat.signOutPending || !bearer.trim();

  const connectionStatus = (
    <span className="connection" title="Kelp server connection through the desktop bridge">
      <i data-live={chat.streamState === "open"} />
      {localMode ? "Local" : hosted ? "Hosted" : "Checking"} · {chat.streamState === "open" ? "live" : chat.streamState}
    </span>
  );

  return (
    <div className="workspace">
      <aside className="rail" aria-label="Thread navigation">
        <header className="rail-mast">
          <div className="brand"><span className="brand-mark"><WavesRoundedIcon /></span>Kelp</div>
          <Tooltip title={mode === "dark" ? "Light theme" : "Dark theme"}>
            <IconButton aria-label="Toggle theme" onClick={toggle} size="small">
              {mode === "dark" ? <LightModeRoundedIcon /> : <DarkModeRoundedIcon />}
            </IconButton>
          </Tooltip>
        </header>
        <div className="rail-tools">
          <Button
            className="new-thread"
            aria-label="New chat"
            disabled={chat.phase !== "ready" || chat.actionsBlocked}
            onClick={() => void chat.newChat()}
            startIcon={<AddRoundedIcon />}
          >
            New chat
          </Button>
          <div className="thread-search" title="Search threads (Ctrl/⌘ K)">
            <IconButton aria-label="Search conversations" size="small" onClick={() => searchRef.current?.focus()}>
              <SearchRoundedIcon />
            </IconButton>
            <InputBase
              inputRef={searchRef}
              value={threadFilter}
              onChange={(event) => setThreadFilter(event.target.value)}
              inputProps={{ "aria-label": "Search threads" }}
              placeholder="Search threads"
            />
            <Tooltip title="Filter conversations">
              <IconButton aria-label="Filter conversations" size="small"><TuneRoundedIcon /></IconButton>
            </Tooltip>
          </div>
        </div>
        <div className="rail-heading"><h2>Threads</h2><span>{visibleThreads.length}</span></div>
        <nav className="thread-list" aria-label="Threads">
          {chat.phase === "loading" ? (
            <CircularProgress size={20} aria-label="Loading threads" />
          ) : visibleThreads.length === 0 ? (
            <p>{threadFilter.trim() ? "No matching conversations." : "No conversations yet."}</p>
          ) : visibleThreads.map((thread) => {
            const count = thread.message_count ?? 0;
            return (
              <button
                className="thread-row"
                ref={thread.id === chat.activeId ? selectedThreadRef : undefined}
                key={thread.id}
                type="button"
                aria-label={thread.title === "New chat" ? "Open New chat" : thread.title || "Untitled"}
                aria-current={thread.id === chat.activeId ? "page" : undefined}
                disabled={chat.actionsBlocked}
                onClick={() => void chat.openThread(thread.id)}
              >
                <ChatBubbleOutlineRoundedIcon className="thread-icon" />
                <span className="thread-copy">
                  <span className="thread-title">{thread.title || "Untitled"}</span>
                  <span className="thread-meta">Kelp VM <i>·</i> {count} {count === 1 ? "message" : "messages"}</span>
                </span>
                <span className="thread-age">{relativeAge(thread.updated_at)}</span>
              </button>
            );
          })}
        </nav>
        <footer className="rail-footer">
          <span className="settled"><CheckCircleOutlineRoundedIcon /> {settledCount} settled</span>
          <Tooltip title={hosted ? "Sign out" : "Settings"}>
            <IconButton size="small" aria-label={hosted ? "Sign out" : "Settings"} onClick={
              hosted ? () => {
                viewer.disconnect();
                void chat.signOut();
              } : undefined
            }><SettingsRoundedIcon /></IconButton>
          </Tooltip>
          <Tooltip title="More"><IconButton size="small" aria-label="More"><MoreHorizRoundedIcon /></IconButton></Tooltip>
        </footer>
      </aside>
      <main className="desk">
        <header className="desk-header">
          <div className="desk-heading">
            <div className="location"><FolderOpenRoundedIcon /> Workspace <span>/</span> Threads</div>
            <h1 title={chat.activeThread?.title}>{chat.activeThread?.title ?? "New chat"}</h1>
          </div>
          <div className="view-tools">
            {computerOpen && connectionStatus}
            <Tabs
              className="view-switch"
              aria-label="Workspace view"
              value={hosted && computerOpen ? "computer" : "chat"}
              onChange={(_, value: "chat" | "computer") => {
                if (value === "chat") setComputerPanelOpen(false);
              }}
            >
              <Tab value="chat" label="Chat" icon={<ChatBubbleOutlineRoundedIcon />} iconPosition="start" />
              {hosted && (
                <Tab
                  value="computer"
                  onClick={() => setComputerPanelOpen((open) => !open)}
                  label={<span>Computer · {buttonStatusLabel(viewer.status)}</span>}
                />
              )}
            </Tabs>
            {!computerOpen && (
              <>
                <Tooltip title="Search threads">
                  <IconButton size="small" aria-label="Search threads" onClick={() => searchRef.current?.focus()}><SearchRoundedIcon /></IconButton>
                </Tooltip>
                <Tooltip title="More"><IconButton size="small" aria-label="More chat options"><MoreHorizRoundedIcon /></IconButton></Tooltip>
              </>
            )}
          </div>
        </header>

        {/* Panel toggle. The chat surface renders only while the Computer
            panel is closed; the Computer panel below is always mounted. */}
        {!computerOpen && (
          <>
            {chat.lifecyclePending && !chat.failure && (
              <Alert
                severity="info"
                sx={{ mx: 3, mt: 2 }}
                action={
                  <Button color="inherit" size="small" onClick={() => void chat.recover()}>
                    Retry
                  </Button>
                }
              >
                Waiting for the live turn to catch up.
              </Alert>
            )}

            {(chat.failure || (!chat.lifecyclePending && chat.needsReconnect)) && (
              <Alert
                severity="error"
                sx={{ mx: 3, mt: 2 }}
                action={
                  <Stack direction="row" spacing={1}>
                    <Button color="inherit" size="small" onClick={() => void chat.recover()}>
                      Retry
                    </Button>
                    {hosted && (
                      <Button color="inherit" size="small" onClick={() => setAskSignIn(true)}>
                        Sign in
                      </Button>
                    )}
                  </Stack>
                }
              >
                {chat.failure?.message ?? "The live stream dropped."}
              </Alert>
            )}

            <div className="transcript" ref={transcriptRef} onScroll={(event) => {
              const pane = event.currentTarget;
              followingReply.current = pane.scrollHeight - pane.clientHeight - pane.scrollTop < 24;
            }}>
              {chat.messages.length > 0 ? (
                <div className="message-list">
                  {chat.messages.map((message) => (
                    <MessageRow
                      key={message.id}
                      message={message}
                      onDecide={hosted && !chat.actionsBlocked && !chat.lifecyclePending ? chat.decide : undefined}
                      onRetry={
                        message.turn_id &&
                        message.turn_id === retryTurnId &&
                        !retriedTurns.has(message.turn_id)
                          ? retryMessage
                          : undefined
                      }
                      retryDisabled={!chat.sendTarget || chat.dispatchPending}
                      computer={computerCards}
                    />
                  ))}
                </div>
              ) : (
                <section className="welcome">
                  <div className="welcome-emblem" aria-hidden="true"><WavesRoundedIcon /></div>
                  <h2>What can I help with?</h2>
                  <div className="suggestions">
                    {SUGGESTIONS.map(({ icon: Icon, label, detail, prompt }) => (
                      <button key={label} type="button" disabled={chat.busy} onClick={() => setDraft(prompt)}>
                        <Icon />
                        <span><strong>{label}</strong><small>{detail}</small></span>
                        <ArrowOutwardRoundedIcon />
                      </button>
                    ))}
                  </div>
                </section>
              )}
            </div>
            <footer className="composer-dock">
              <div className="composer-column">
                <div className="composer">
                  <InputBase
                    className="draft"
                    value={draft}
                    onChange={(event) => setDraft(event.target.value)}
                    onKeyDown={(event) => {
                      if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
                        event.preventDefault();
                        submit();
                      }
                    }}
                    placeholder={
                      chat.activeId
                        ? chat.messages.length === 0 ? "Ask Kelp… e.g. Sort my inbox" : "Ask Kelp…"
                        : "Start a new chat first"
                    }
                    inputProps={{ "aria-label": "Message Kelp" }}
                    disabled={!chat.activeId}
                    multiline
                    maxRows={6}
                  />
                  <div className="composer-tools">
                    <Tooltip title="Attach a file"><span><IconButton size="small" disabled aria-label="Attach a file"><AttachFileRoundedIcon /></IconButton></span></Tooltip>
                    <span className="tool-divider" />
                    <Tooltip title="Screen access — not wired yet">
                      <Button size="small" startIcon={<ScreenshotMonitorRoundedIcon />}>Screen</Button>
                    </Tooltip>
                    <Tooltip title="Voice — not wired yet">
                      <Button size="small" startIcon={<MicRoundedIcon />}>Voice</Button>
                    </Tooltip>
                    <span className="spacer" />
                    {chat.busy && !chat.lifecyclePending ? (
                      <Button className="dispatch" size="small" startIcon={<StopRoundedIcon />} aria-label="Stop"
                        disabled={chat.actionsBlocked} onClick={() => void chat.stop()}>Stop</Button>
                    ) : (
                      <Button className="dispatch" size="small" endIcon={<ArrowUpwardRoundedIcon />} aria-label="Send"
                        onClick={submit} disabled={!canSend}>Send</Button>
                    )}
                  </div>
                </div>
                <div className="composer-caption">
                  {connectionStatus}
                  <span><kbd>Enter</kbd> to send <b>·</b> <kbd>Shift + Enter</kbd> for a new line</span>
                </div>
              </div>
            </footer>
          </>
        )}

        {/* Hosted only. The Local sidecar has no viewer capability, so the
            pane — and with it any RFB auto-connect — is not mounted there at
            all. On hosted the panel stays mounted once, for the app's whole
            lifetime: hiding it must preserve the RFB session, WebSocket, and
            framebuffer. Hidden means display:none + inert — out of the tab
            order, with no pointer or keyboard capture. */}
        {hosted && (
          <Box
            inert={!computerOpen}
            sx={{ display: computerOpen ? "flex" : "none", flex: 1, minHeight: 0 }}
          >
            <ComputerPane viewer={viewer} />
          </Box>
        )}
      </main>

      {/* The bearer dialog exists only for a confirmed hosted backend: Local
          never mounts it, and unknown modes cannot prove auth is available. */}
      {hosted && (
        <Dialog open={chat.phase === "signed-out" || askSignIn} fullWidth maxWidth="xs">
          <DialogTitle>Sign in</DialogTitle>
          <DialogContent>
            <DialogContentText sx={{ mb: 2 }}>
              Paste the owner bearer once. It is exchanged for a session; the
              bridge holds the cookies, not the page.
            </DialogContentText>
            {chat.signOutNotice && (
              <Alert severity="warning" sx={{ mb: 2 }}>
                {SIGN_OUT_NOTICE[chat.signOutNotice]}
              </Alert>
            )}
            <TextField
              autoFocus
              fullWidth
              type="password"
              label="Kelp owner bearer"
              value={bearer}
              onChange={(event) => setBearer(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter" && !signInBlocked) {
                  setAskSignIn(false);
                  void chat.signIn(bearer.trim());
                  setBearer("");
                }
              }}
              helperText={
                chat.signOutPending ? "Waiting for the previous sign-out to finish." : undefined
              }
            />
            {chat.failure && chat.phase === "signed-out" && (
              <Alert severity="error" sx={{ mt: 2 }}>
                {chat.failure.message}
              </Alert>
            )}
          </DialogContent>
          <DialogActions>
            <Button
              variant="contained"
              disabled={signInBlocked}
              onClick={() => {
                if (signInBlocked) return;
                setAskSignIn(false);
                void chat.signIn(bearer.trim());
                setBearer("");
              }}
            >
              Sign in
            </Button>
          </DialogActions>
        </Dialog>
      )}
    </div>
  );
}

function MessageRow({
  message,
  onDecide,
  onRetry,
  retryDisabled,
  computer,
}: {
  message: Message;
  onDecide?: (id: string, decision: "approve" | "deny") => void;
  onRetry?: (turnId: string) => void;
  retryDisabled?: boolean;
  computer?: ComputerCardHost;
}) {
  const mine = message.role === "user";
  const failed = isFailedReply(message);
  // A message can carry only tool, approval, or artifact blocks — no text — so
  // "thinking…" is only right when there is genuinely nothing to render yet.
  const renderable =
    message.blocks.some((block) => (block.type === "text" ? Boolean(block.text) : true)) ||
    (message.sources?.length ?? 0) > 0;
  const time = messageTime(message);
  return (
    <article className={mine ? "message own" : "message assistant"}>
      <header className="message-meta">
        {!mine && <span className="speaker-mark"><WavesRoundedIcon /></span>}
        <strong>{mine ? "You" : "Kelp"}</strong>
        {time && <span className="message-time">{time}</span>}
      </header>
      <div className="message-content">
        {renderable ? (
          <MessageBody message={message} onDecide={onDecide} computer={computer} />
        ) : (
          <MessagePlaceholder message={message} />
        )}
        {failed && onRetry && message.turn_id ? (
          <Button
            size="small"
            color="inherit"
            startIcon={<ReplayRoundedIcon />}
            disabled={retryDisabled}
            onClick={() => onRetry(message.turn_id!)}
            sx={{ mt: 1, px: 0.5 }}
          >
            Try again
          </Button>
        ) : null}
      </div>
    </article>
  );
}
