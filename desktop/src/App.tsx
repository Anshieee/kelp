import { useEffect, useMemo, useRef, useState } from "react";
import {
  Alert,
  Avatar,
  Box,
  Button,
  CircularProgress,
  Dialog,
  DialogActions,
  DialogContent,
  DialogContentText,
  DialogTitle,
  Divider,
  Drawer,
  IconButton,
  InputBase,
  Stack,
  Tab,
  Tabs,
  TextField,
  Tooltip,
  Typography,
} from "@mui/material";
import { useTheme } from "@mui/material/styles";
import ArrowUpwardRoundedIcon from "@mui/icons-material/ArrowUpwardRounded";
import AttachFileRoundedIcon from "@mui/icons-material/AttachFileRounded";
import ChevronRightRoundedIcon from "@mui/icons-material/ChevronRightRounded";
import CloudRoundedIcon from "@mui/icons-material/CloudRounded";
import DarkModeRoundedIcon from "@mui/icons-material/DarkModeRounded";
import EditRoundedIcon from "@mui/icons-material/EditRounded";
import LightModeRoundedIcon from "@mui/icons-material/LightModeRounded";
import MicRoundedIcon from "@mui/icons-material/MicRounded";
import MoreHorizRoundedIcon from "@mui/icons-material/MoreHorizRounded";
import ReplayRoundedIcon from "@mui/icons-material/ReplayRounded";
import ScreenshotMonitorRoundedIcon from "@mui/icons-material/ScreenshotMonitorRounded";
import SearchRoundedIcon from "@mui/icons-material/SearchRounded";
import SettingsRoundedIcon from "@mui/icons-material/SettingsRounded";
import SmartToyRoundedIcon from "@mui/icons-material/SmartToyRounded";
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

const DRAWER_WIDTH = 280;

const SUGGESTIONS = [
  "Sort my inbox and show me what needs a reply",
  "Turn this report into a one-page brief",
  "Follow up on an unpaid invoice, politely",
  "Plan my week around three deadlines",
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
  const { mode, toggle, tokens } = useKelpTheme();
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
  const hasDraft = draft.trim().length > 0;
  const submit = () => {
    if (canSend) void submitDraft(chat.sendTarget);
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

  return (
    <Box sx={{ display: "flex", height: "100%" }}>
      <Drawer
        variant="permanent"
        sx={{
          width: DRAWER_WIDTH,
          flexShrink: 0,
          "& .MuiDrawer-paper": {
            width: DRAWER_WIDTH,
            boxSizing: "border-box",
            borderRight: `1px solid ${tokens.hairlineBorder}`,
            background: tokens.sidebarSurface,
            display: "flex",
            flexDirection: "column",
          },
        }}
      >
        <Stack direction="row" alignItems="center" spacing={0.5} sx={{ px: 2, pt: 2, pb: 1 }}>
          <Typography variant="h6" sx={{ letterSpacing: "-0.03em" }}>
            kelp
          </Typography>
          <Box sx={{ flex: 1 }} />
          <Tooltip
            title={mode === "dark" ? "Light" : "Dark"}
            placement="left"
            enterDelay={400}
          >
            <IconButton
              size="small"
              aria-label="Toggle theme"
              onClick={toggle}
              sx={{ color: "text.secondary" }}
            >
              {mode === "dark" ? <LightModeRoundedIcon fontSize="small" /> : <DarkModeRoundedIcon fontSize="small" />}
            </IconButton>
          </Tooltip>
          <Tooltip title="Search">
            <IconButton
              size="small"
              aria-label="Search conversations"
              onClick={() => searchRef.current?.focus()}
              sx={{ color: "text.secondary" }}
            >
              <SearchRoundedIcon fontSize="small" />
            </IconButton>
          </Tooltip>
          <Tooltip title="New chat">
            <span>
              <IconButton
                size="small"
                aria-label="New chat"
                onClick={() => void chat.newChat()}
                disabled={chat.phase !== "ready" || chat.actionsBlocked}
                sx={{
                  width: 28,
                  height: 28,
                  borderRadius: "8px",
                  bgcolor: tokens.accent,
                  color: tokens.accentContrast,
                  "&:hover": { bgcolor: tokens.accent },
                  "&.Mui-disabled": { bgcolor: "action.hover", color: "text.disabled" },
                }}
              >
                <EditRoundedIcon sx={{ fontSize: 16 }} />
              </IconButton>
            </span>
          </Tooltip>
        </Stack>

        <Box sx={{ px: 1.5, pb: 1.25 }}>
          <Stack direction="row" spacing={0.5} alignItems="center">
            <Box
              sx={{
                display: "flex",
                alignItems: "center",
                gap: 0.75,
                height: 32,
                px: 1,
                flex: 1,
                borderRadius: "9px",
                bgcolor: "background.paper",
                border: "1px solid",
                borderColor: "divider",
                "&:focus-within": { borderColor: tokens.focusRing },
              }}
            >
              <SearchRoundedIcon sx={{ fontSize: 16, color: "text.secondary", flexShrink: 0 }} />
              <InputBase
                inputRef={searchRef}
                value={threadFilter}
                onChange={(event) => setThreadFilter(event.target.value)}
                placeholder="Search"
                sx={{ flex: 1, fontSize: 13, color: "text.primary" }}
              />
              <Typography sx={{ fontSize: 9.5, color: "text.secondary", border: `1px solid ${tokens.hairlineBorder}`, borderRadius: "4px", px: 0.4, lineHeight: 1.5 }}>
                ⌘K
              </Typography>
            </Box>
            <IconButton size="small" aria-label="Filter conversations" sx={{ color: "text.secondary" }}>
              <TuneRoundedIcon sx={{ fontSize: 17 }} />
            </IconButton>
          </Stack>
        </Box>

        <Box sx={{ flex: 1, overflowY: "auto", px: 1 }}>
          {chat.phase === "loading" ? (
            <Stack sx={{ alignItems: "center", pt: 3 }}>
              <CircularProgress size={20} />
            </Stack>
          ) : visibleThreads.length === 0 ? (
            <Typography variant="body2" color="text.secondary" sx={{ px: 1.5, pt: 1 }}>
              {threadFilter.trim() ? "No matching conversations." : "No conversations yet."}
            </Typography>
          ) : (
            <>
              <Stack direction="row" alignItems="center" spacing={0.75} sx={{ px: 1, pt: 0.75, pb: 0.75 }}>
                <Typography sx={{ fontSize: 11, fontWeight: 700, letterSpacing: "0.06em", textTransform: "uppercase", color: "text.secondary" }}>
                  Threads
                </Typography>
                <Typography sx={{ fontSize: 11, color: "text.secondary" }}>{visibleThreads.length}</Typography>
                <Box sx={{ flex: 1 }} />
              </Stack>
              {visibleThreads.map((thread) => {
                const active = thread.id === chat.activeId;
                return (
                  <Box
                    key={thread.id}
                    role="button"
                    aria-label={thread.title === "New chat" ? "Open New chat" : undefined}
                    aria-disabled={chat.actionsBlocked || undefined}
                    onClick={() => {
                      if (!chat.actionsBlocked) void chat.openThread(thread.id);
                    }}
                    sx={{
                      px: 1,
                      py: 0.5,
                      mb: 0.15,
                      borderRadius: "10px",
                      cursor: chat.actionsBlocked ? "default" : "pointer",
                      bgcolor: active
                        ? mode === "dark"
                          ? "rgba(255,255,255,0.04)"
                          : "rgba(25,24,23,0.04)"
                        : "transparent",
                      border: "1px solid",
                      borderColor: "transparent",
                      borderLeft: active ? `2px solid ${tokens.accent}` : "2px solid transparent",
                      boxShadow: "none",
                      "&:hover": {
                        bgcolor: active
                          ? mode === "dark"
                            ? "rgba(255,255,255,0.06)"
                            : "rgba(25,24,23,0.06)"
                          : "action.hover",
                      },
                    }}
                  >
                    <Stack direction="row" alignItems="center" spacing={0.75}>
                      <Box
                        sx={{
                          width: 6,
                          height: 6,
                          borderRadius: "50%",
                          flexShrink: 0,
                          bgcolor: active ? tokens.accent : tokens.textMuted,
                        }}
                      />
                      <Typography noWrap sx={{ fontSize: 13, fontWeight: active ? 600 : 400, color: "text.primary", flex: 1, minWidth: 0 }}>
                        {thread.title || "Untitled"}
                      </Typography>
                      <Typography sx={{ fontSize: 10.5, color: "text.secondary", flexShrink: 0 }}>
                        {relativeAge(thread.updated_at)}
                      </Typography>
                    </Stack>
                    <Stack direction="row" alignItems="center" spacing={0.4} sx={{ pl: 1.75, mt: 0.1, minWidth: 0 }}>
                      <CloudRoundedIcon sx={{ fontSize: 12, color: "text.secondary", flexShrink: 0 }} />
                      <Typography
                        noWrap
                        sx={{ fontSize: 10.5, color: "text.secondary", minWidth: 0, overflow: "hidden", textOverflow: "ellipsis" }}
                      >
                        Kelp VM
                      </Typography>
                      <Box sx={{ flex: 1 }} />
                      <Typography sx={{ fontSize: 10, color: "text.secondary", flexShrink: 0, whiteSpace: "nowrap" }}>
                        {thread.message_count ?? 0} {(thread.message_count ?? 0) === 1 ? "msg" : "msgs"}
                      </Typography>
                    </Stack>
                  </Box>
                );
              })}
            </>
          )}
        </Box>

        <Divider />
        <Stack direction="row" alignItems="center" spacing={0.5} sx={{ px: 1.5, height: 36 }}>
          <Typography sx={{ fontSize: 11, color: "text.secondary" }}>Settled</Typography>
          <Typography sx={{ fontSize: 11, fontWeight: 600, color: "text.primary" }}>{settledCount}</Typography>
          <ChevronRightRoundedIcon sx={{ fontSize: 14, color: "text.secondary" }} />
          <Box sx={{ flex: 1 }} />
          <Divider orientation="vertical" flexItem sx={{ my: 1, mx: 0.25 }} />
          <Stack direction="row" alignItems="center" spacing={0.25}>
            <Tooltip title={hosted ? "Sign out" : "Settings"}>
              <IconButton
                size="small"
                aria-label={hosted ? "Sign out" : "Settings"}
                onClick={
                  hosted
                    ? () => {
                        // The viewer's socket must not outlive the session it belongs to.
                        viewer.disconnect();
                        void chat.signOut();
                      }
                    : undefined
                }
                sx={{ width: 28, height: 28, color: "text.secondary" }}
              >
                <SettingsRoundedIcon sx={{ fontSize: 16 }} />
              </IconButton>
            </Tooltip>
            <Tooltip title="More">
              <IconButton size="small" aria-label="More" sx={{ width: 28, height: 28, color: "text.secondary" }}>
                <MoreHorizRoundedIcon sx={{ fontSize: 16 }} />
              </IconButton>
            </Tooltip>
          </Stack>
        </Stack>
      </Drawer>

      <Box sx={{ flex: 1, display: "flex", flexDirection: "column", minWidth: 0 }}>
        <Stack
          direction="row"
          alignItems="center"
          spacing={1}
          sx={{ px: 3, py: 1.5, borderBottom: `1px solid ${tokens.hairlineBorder}` }}
        >
          <Typography variant="subtitle1" noWrap sx={{ flex: 1, fontWeight: 600 }}>
            {chat.activeThread?.title ?? "New chat"}
          </Typography>
          <Tabs
            value={hosted && computerOpen ? "computer" : "chat"}
            onChange={(_, value: "chat" | "computer") => {
              if (value === "chat") setComputerPanelOpen(false);
            }}
            sx={{ minHeight: 32, mr: 1 }}
          >
            <Tab value="chat" label="Chat" sx={{ minHeight: 32, py: 0, px: 1.5 }} />
            {hosted && (
              <Tab
                value="computer"
                // MUI skips onChange for the already-selected tab; the toggle
                // lives here so a second click closes the panel.
                onClick={() => setComputerPanelOpen((open) => !open)}
                sx={{ minHeight: 32, py: 0, px: 1.5 }}
                label={
                  <Stack component="span" direction="row" spacing={0.75} alignItems="baseline">
                    <span>Computer</span>
                    <Typography
                      component="span"
                      variant="caption"
                      sx={{ color: "text.secondary", fontSize: 11, lineHeight: 1.2 }}
                    >
                      {buttonStatusLabel(viewer.status)}
                    </Typography>
                  </Stack>
                }
              />
            )}
          </Tabs>
          <Stack direction="row" alignItems="center" spacing={0.25} sx={{ pl: 1, borderLeft: `1px solid ${tokens.hairlineBorder}` }}>
          <Stack
            direction="row"
            alignItems="center"
            spacing={0.5}
            sx={{ border: `1px solid ${tokens.hairlineBorder}`, borderRadius: 999, px: 1, py: 0.2 }}
          >
            <Box sx={{ width: 6, height: 6, borderRadius: "50%", bgcolor: chat.streamState === "open" ? "success.main" : "warning.main" }} />
            <Typography sx={{ fontSize: 10.5, color: "text.secondary" }}>
              {localMode ? "Local" : hosted ? "Hosted" : "Checking"} · {chat.streamState === "open" ? "live" : chat.streamState}
            </Typography>
          </Stack>
          {!computerOpen && (
            <>
              <Tooltip title="Search">
                <IconButton size="small">
                  <SearchRoundedIcon fontSize="small" />
                </IconButton>
              </Tooltip>
              <Tooltip title="More">
                <IconButton size="small">
                  <MoreHorizRoundedIcon fontSize="small" />
                </IconButton>
              </Tooltip>
            </>
          )}
          </Stack>
        </Stack>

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

        <Box sx={{ flex: 1, overflowY: "auto", px: 3, py: 3, scrollbarGutter: "stable both-edges" }}>
          {chat.messages.length > 0 ? (
            <Stack spacing={2.5} sx={{ maxWidth: 760, mx: "auto" }}>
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
            </Stack>
          ) : (
            <Stack sx={{ height: "100%", alignItems: "center", justifyContent: "center" }} spacing={3}>
              <Typography variant="h4" align="center">
                What can I help with?
              </Typography>
              <Box
                sx={{
                  display: "grid",
                  gridTemplateColumns: "1fr 1fr",
                  gap: 1,
                  width: "100%",
                  maxWidth: 620,
                }}
              >
                {[
                  ["Sort my inbox", "Show me what needs a reply"],
                  ["Brief a report", "Turn it into one page"],
                  ["Chase an invoice", "Follow up politely"],
                  ["Plan my week", "Around three deadlines"],
                ].map(([label, detail]) => (
                  <Box
                    key={label}
                    role="button"
                    onClick={() => {
                      if (!chat.busy) setDraft(SUGGESTIONS.find((item) => item.startsWith(label.split(" ")[0])) ?? label);
                    }}
                    sx={{
                      minHeight: 62,
                      display: "flex",
                      flexDirection: "column",
                      justifyContent: "center",
                      px: 1.5,
                      py: 1,
                      borderRadius: "10px",
                      border: `1px solid ${tokens.hairlineBorder}`,
                      bgcolor: tokens.raisedSurface,
                      cursor: chat.busy ? "default" : "pointer",
                      "&:hover": { bgcolor: "action.hover", borderColor: tokens.textMuted },
                    }}
                  >
                    <Typography sx={{ fontSize: 12.5, fontWeight: 600, color: "text.primary" }}>
                      {label}
                    </Typography>
                    <Typography sx={{ mt: 0.25, fontSize: 11, color: "text.secondary" }}>
                      {detail}
                    </Typography>
                  </Box>
                ))}
              </Box>
            </Stack>
          )}
        </Box>

        <Box sx={{ px: 3, pb: 3, pt: 1 }}>
          <Stack
            direction="row"
            alignItems="flex-end"
            spacing={1}
            sx={{
              maxWidth: 760,
              mx: "auto",
              border: `1px solid ${tokens.hairlineBorder}`,
              borderRadius: 4,
              px: 1.5,
              py: 1,
              background: tokens.raisedSurface,
              boxShadow: mode === "dark" ? "0 10px 30px rgba(0,0,0,0.35)" : "none",
              transition: "border-color 140ms ease, box-shadow 140ms ease",
              "&:focus-within": {
                borderColor: tokens.focusRing,
                boxShadow:
                  mode === "dark"
                    ? `0 0 0 3px ${tokens.focusRing}2E, 0 10px 30px rgba(0,0,0,0.35)`
                    : `0 0 0 3px ${tokens.focusRing}24`,
              },
            }}
          >
            <Tooltip title="Attach a file">
              <IconButton size="small" disabled>
                <AttachFileRoundedIcon fontSize="small" />
              </IconButton>
            </Tooltip>
            <InputBase
              value={draft}
              onChange={(event) => setDraft(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter" && !event.shiftKey) {
                  event.preventDefault();
                  submit();
                }
              }}
              placeholder={
                chat.activeId
                  ? chat.messages.length === 0
                    ? "Ask Kelp… e.g. Sort my inbox"
                    : "Ask Kelp…"
                  : "Start a new chat first"
              }
              disabled={!chat.activeId}
              multiline
              maxRows={6}
              sx={{ flex: 1, py: 0.75 }}
            />
            <Stack
              direction="row"
              spacing={0.5}
              alignItems="center"
              sx={{ pr: 1, mr: 0.5, borderRight: `1px solid ${tokens.hairlineBorder}` }}
            >
              <Tooltip title="Screen access — not wired yet">
                <Button size="small" startIcon={<ScreenshotMonitorRoundedIcon sx={{ fontSize: 16 }} />} sx={{ minWidth: 0, px: 0.75, color: "text.secondary" }}>
                  Screen
                </Button>
              </Tooltip>
              <Tooltip title="Voice — not wired yet">
                <Button size="small" startIcon={<MicRoundedIcon sx={{ fontSize: 16 }} />} sx={{ minWidth: 0, px: 0.75, color: "text.secondary" }}>
                  Voice
                </Button>
              </Tooltip>
            </Stack>
            {chat.busy && !chat.lifecyclePending ? (
              <IconButton
                size="small"
                aria-label="Stop"
                disabled={chat.actionsBlocked}
                onClick={() => void chat.stop()}
                sx={{ background: "action.hover", color: "text.secondary" }}
              >
                <StopRoundedIcon fontSize="small" />
              </IconButton>
            ) : (
              <Button
                size="small"
                aria-label="Send"
                onClick={submit}
                disabled={!canSend}
                endIcon={<ArrowUpwardRoundedIcon sx={{ fontSize: 16 }} />}
                sx={{
                  minWidth: 72,
                  height: 30,
                  px: 1.25,
                  borderRadius: "999px",
                  fontSize: 12,
                  fontWeight: 600,
                  textTransform: "none",
                  background: hasDraft ? tokens.accent : "action.hover",
                  color: hasDraft ? tokens.accentContrast : tokens.textMuted,
                  "&:hover": { background: hasDraft ? tokens.accent : "action.selected" },
                  "&.Mui-disabled": {
                    background: hasDraft ? tokens.accent : "action.hover",
                    color: hasDraft ? tokens.accentContrast : tokens.textMuted,
                    opacity: hasDraft ? 0.7 : 1,
                  },
                }}
              >
                Send
              </Button>
            )}
          </Stack>

          <Typography variant="caption" align="center" display="block" sx={{ mt: 1, color: "text.secondary" }}>
            Connected to the Kelp server through the desktop bridge.
          </Typography>
        </Box>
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
      </Box>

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
    </Box>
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
  const theme = useTheme();
  const kelp = theme.kelp;
  const bodyText = message.blocks
    .map((block) => (block.type === "text" ? block.text ?? "" : ""))
    .join(" ")
    .trim();
  const bubbleRadius = bodyText.length <= 72 && !bodyText.includes("\n") ? "10px" : "14px";
  const failed = isFailedReply(message);
  // A message can carry only tool, approval, or artifact blocks — no text — so
  // "thinking…" is only right when there is genuinely nothing to render yet.
  const renderable =
    message.blocks.some((block) => (block.type === "text" ? Boolean(block.text) : true)) ||
    (message.sources?.length ?? 0) > 0;
  const time = messageTime(message);
  return (
    <Box sx={{ display: "flex", flexDirection: "column", alignItems: mine ? "flex-end" : "flex-start" }}>
      <Stack direction={mine ? "row-reverse" : "row"} spacing={1} alignItems="center">
        <Avatar
          sx={{
            width: 30,
            height: 30,
            bgcolor: mine ? kelp.hairlineBorder : kelp.textSecondary,
            color: mine ? "text.primary" : kelp.appBackground,
          }}
        >
          {mine ? "A" : <SmartToyRoundedIcon sx={{ fontSize: 18 }} />}
        </Avatar>
        <Typography sx={{ fontSize: 12, fontWeight: 500 }}>
          {mine ? "You" : "Kelp"}
        </Typography>
        {time ? (
          <Typography sx={{ fontSize: 10.5, color: "text.secondary" }}>{time}</Typography>
        ) : null}
      </Stack>
      <Box
        sx={{
          maxWidth: "min(calc(100% - 42px), 592px)",
          ml: mine ? 0 : "42px",
          mr: mine ? "42px" : 0,
          minWidth: 0,
          px: 2,
          py: 1.25,
          borderRadius: bubbleRadius,
          // Tail corner: the corner nearest the avatar stays tight, while the
          // body radius is capped so a one-line bubble is not a capsule.
          borderTopRightRadius: mine ? "4px" : bubbleRadius,
          borderTopLeftRadius: mine ? bubbleRadius : "4px",
          background:
            theme.palette.mode === "dark"
              ? mine
                ? kelp.selectedRowSurface
                : "transparent"
              : mine
                ? "rgba(214,232,216,0.7)"
                : "transparent",
        }}
      >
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
      </Box>
    </Box>
  );
}
