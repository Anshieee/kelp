import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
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
  ListItemButton,
  ListItemText,
  Stack,
  Tab,
  Tabs,
  TextField,
  Tooltip,
  Typography,
} from "@mui/material";
import AddRoundedIcon from "@mui/icons-material/AddRounded";
import ArrowUpwardRoundedIcon from "@mui/icons-material/ArrowUpwardRounded";
import AttachFileRoundedIcon from "@mui/icons-material/AttachFileRounded";
import CalendarMonthOutlinedIcon from "@mui/icons-material/CalendarMonthOutlined";
import ChatBubbleOutlineRoundedIcon from "@mui/icons-material/ChatBubbleOutlineRounded";
import DarkModeOutlinedIcon from "@mui/icons-material/DarkModeOutlined";
import DescriptionOutlinedIcon from "@mui/icons-material/DescriptionOutlined";
import DesktopWindowsOutlinedIcon from "@mui/icons-material/DesktopWindowsOutlined";
import LightModeOutlinedIcon from "@mui/icons-material/LightModeOutlined";
import LogoutRoundedIcon from "@mui/icons-material/LogoutRounded";
import MailOutlineRoundedIcon from "@mui/icons-material/MailOutlineRounded";
import MicNoneRoundedIcon from "@mui/icons-material/MicNoneRounded";
import PersonOutlineRoundedIcon from "@mui/icons-material/PersonOutlineRounded";
import ReceiptLongOutlinedIcon from "@mui/icons-material/ReceiptLongOutlined";
import ReplayRoundedIcon from "@mui/icons-material/ReplayRounded";
import SearchRoundedIcon from "@mui/icons-material/SearchRounded";
import StopRoundedIcon from "@mui/icons-material/StopRounded";

import { MessageBody, MessagePlaceholder, type ComputerCardHost } from "./Blocks";
import ComputerPane from "./ComputerPane";
import { computerCardAnchors } from "./chatEvents";
import { buttonStatusLabel } from "./computerViewer";
import type { Message, Thread } from "./bridge";
import { useChat, useChatDraft, type SignOutNoticeCode } from "./useChat";
import { useThemeMode } from "./useThemeMode";
import { useViewer } from "./useViewer";

const DRAWER_WIDTH = "clamp(236px, 24vw, 300px)";

const SUGGESTIONS = [
  { label: "Sort my inbox", detail: "Show me what needs a reply", prompt: "Sort my inbox and show me what needs a reply", Icon: MailOutlineRoundedIcon },
  { label: "Brief a report", detail: "Turn it into one page", prompt: "Turn this report into a one-page brief", Icon: DescriptionOutlinedIcon },
  { label: "Chase an invoice", detail: "Follow up politely", prompt: "Follow up on an unpaid invoice, politely", Icon: ReceiptLongOutlinedIcon },
  { label: "Plan my week", detail: "Around three deadlines", prompt: "Plan my week around three deadlines", Icon: CalendarMonthOutlinedIcon },
];

const toolStyle = {
  color: "text.secondary", fontSize: 12.5, fontWeight: 500, px: 1, minWidth: 0,
  "& .MuiButton-startIcon": { mr: 0.75, ml: 0 },
};
const sendStyle = {
  width: 36, height: 36, borderRadius: "50%", bgcolor: "primary.main", color: "primary.contrastText",
  "&:hover": { bgcolor: "primary.dark" },
  "&.Mui-disabled": { bgcolor: "primary.main", color: "primary.contrastText", opacity: 0.62 },
};

function PanelToggle({ open, onClick }: { open: boolean; onClick: () => void }) {
  const label = open ? "Hide sidebar" : "Show sidebar";
  return (
    <Tooltip title={label}>
      <IconButton size="small" aria-label={label} aria-expanded={open} onClick={onClick}>
        <svg width="20" height="20" viewBox="0 0 20 20" fill="none" stroke="currentColor" strokeWidth="1.55">
          <rect x="2" y="3" width="16" height="14" rx="3" />
          <path d="M8 3v14" />
        </svg>
      </IconButton>
    </Tooltip>
  );
}

function KelpTile({ size }: { size: number }) {
  return (
    <Box
      aria-hidden="true"
      sx={{
        flex: "none", width: size, height: size, display: "grid", placeItems: "center",
        background: "linear-gradient(140deg, #20AF92, #067469 88%)", color: "#fff",
        borderRadius: "32%", fontSize: size * 0.74,
      }}
    >
      <span className="kelp-mark" />
    </Box>
  );
}

function messageCount(count: number) {
  return `${count} ${count === 1 ? "message" : "messages"}`;
}

function groupThreads(threads: Thread[], filter: string) {
  const query = filter.trim().toLowerCase();
  const today = new Date();
  today.setHours(0, 0, 0, 0);
  const yesterday = new Date(today);
  yesterday.setDate(today.getDate() - 1);
  const groups = new Map<string, Thread[]>();
  for (const thread of threads) {
    if (query && !(thread.title || "Untitled").toLowerCase().includes(query)) continue;
    const updated = new Date(thread.updated_at);
    const label = updated >= today ? "Today" : updated >= yesterday ? "Yesterday" : "Earlier";
    if (!groups.has(label)) groups.set(label, []);
    groups.get(label)!.push(thread);
  }
  return Array.from(groups, ([label, threads]) => ({ label, threads }));
}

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
  const { mode, toggle, tokens } = useThemeMode();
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

  const composerRef = useRef<HTMLTextAreaElement | null>(null);
  const transcriptRef = useRef<HTMLDivElement | null>(null);
  const followReply = useRef(false);
  const [sidebarOpen, setSidebarOpen] = useState(true);
  const groups = useMemo(() => groupThreads(chat.threads, threadFilter), [chat.threads, threadFilter]);
  const live = chat.streamState === "open";

  useEffect(() => {
    const search = (event: KeyboardEvent) => {
      if (event.shiftKey || !(event.metaKey || event.ctrlKey) || event.key.toLowerCase() !== "k") return;
      event.preventDefault();
      setSidebarOpen(true);
      requestAnimationFrame(() => searchRef.current?.select());
    };
    window.addEventListener("keydown", search);
    return () => window.removeEventListener("keydown", search);
  }, []);

  // Open history at its beginning. Follow new output until the reader scrolls away.
  useLayoutEffect(() => {
    followReply.current = false;
    if (transcriptRef.current) transcriptRef.current.scrollTop = 0;
  }, [chat.activeId]);

  useLayoutEffect(() => {
    const el = transcriptRef.current;
    if (el && followReply.current) el.scrollTop = el.scrollHeight;
  }, [chat.messages]);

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
  const submit = () => {
    if (!canSend) return;
    followReply.current = true;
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

  return (
    <Box sx={{ display: "flex", height: "100%", overflow: "hidden" }}>
      <Drawer
        variant="permanent"
        className="sidebar"
        sx={{
          width: sidebarOpen ? DRAWER_WIDTH : 0,
          flexShrink: 0,
          "& .MuiDrawer-paper": {
            width: sidebarOpen ? DRAWER_WIDTH : 0,
            overflow: "hidden",
            borderRight: sidebarOpen ? "1px solid" : 0,
            borderColor: "divider",
            bgcolor: tokens.sidebarSurface,
          },
        }}
      >
        <Stack inert={!sidebarOpen} sx={{ width: DRAWER_WIDTH, height: "100%" }}>
          <Stack direction="row" alignItems="center" sx={{ pl: 2.25, pr: 1.75, height: 68, flexShrink: 0 }}>
            <Box component="span" className="kelp-mark" sx={{ fontSize: 34, color: "primary.main" }} />
            <Typography sx={{ ml: 0.75, fontSize: 23, fontWeight: 600, letterSpacing: "-0.05em", flex: 1 }}>
              Kelp
            </Typography>
            <PanelToggle open={sidebarOpen} onClick={() => setSidebarOpen(false)} />
          </Stack>

          <Stack spacing={1.25} sx={{ px: 2 }}>
            <Button
              variant="contained"
              aria-label="New chat"
              startIcon={<AddRoundedIcon />}
              onClick={() => void chat.newChat()}
              disabled={chat.phase !== "ready" || chat.actionsBlocked}
              sx={{ height: 40, fontSize: 14, borderRadius: "10px", "& .MuiButton-startIcon": { mr: 0.75 } }}
            >
              New chat
            </Button>
            <Stack
              direction="row"
              alignItems="center"
              spacing={1}
              sx={{
                px: 1.25, height: 37, fontSize: 13, cursor: "text",
                bgcolor: "background.paper", borderRadius: "10px",
                border: "1px solid", borderColor: "divider",
                "&:focus-within": { borderColor: tokens.focusRing, boxShadow: `0 0 0 3px ${tokens.focusRing}1F` },
              }}
              onClick={() => searchRef.current?.focus()}
            >
              <SearchRoundedIcon sx={{ fontSize: 18, color: "text.secondary" }} />
              <input
                ref={searchRef}
                type="search"
                className="thread-search"
                aria-label="Search conversations"
                value={threadFilter}
                onChange={(event) => setThreadFilter(event.target.value)}
                placeholder="Search threads"
              />
              {!threadFilter && (
                <Typography component="kbd" sx={{ fontSize: 10.5, color: "text.secondary", lineHeight: "18px", px: 0.6, border: "1px solid", borderColor: "divider", borderRadius: "5px" }}>
                  {typeof navigator !== "undefined" && /Mac/.test(navigator.platform) ? "⌘ K" : "Ctrl K"}
                </Typography>
              )}
            </Stack>
          </Stack>

          <Box component="nav" aria-label="Threads" className="scroll-region" sx={{ flex: 1, minHeight: 0, overflowY: "auto", mt: 1, px: 1.25 }}>
            {chat.phase === "loading" ? (
              <Stack sx={{ alignItems: "center", pt: 3 }}>
                <CircularProgress size={20} />
              </Stack>
            ) : groups.length === 0 ? (
              <Typography variant="body2" color="text.secondary" sx={{ px: 1.5, pt: 2 }}>
                {threadFilter.trim() ? "No matching conversations." : "No conversations yet."}
              </Typography>
            ) : groups.map((group) => (
              <Box key={group.label}>
                <Typography sx={{ px: 1.5, pt: 1.5, pb: 0.75, fontSize: 11, lineHeight: "16px", textTransform: "uppercase", letterSpacing: "0.085em", fontWeight: 600, color: "text.disabled" }}>
                  {group.label}
                </Typography>
                {group.threads.map((thread) => (
                  <ListItemButton
                    key={thread.id}
                    selected={thread.id === chat.activeId}
                    aria-current={thread.id === chat.activeId ? "page" : undefined}
                    aria-label={thread.title === "New chat" ? "Open New chat" : undefined}
                    disabled={chat.actionsBlocked}
                    onClick={() => void chat.openThread(thread.id)}
                    title={`${thread.title || "Untitled"} · ${messageCount(thread.message_count ?? 0)} · Kelp VM`}
                    sx={{
                      height: 37, px: 1.5, borderRadius: "9px",
                      "&.Mui-selected, &.Mui-selected:hover": { bgcolor: tokens.selectedRowSurface, color: "primary.main" },
                      "&.Mui-selected .MuiListItemText-primary": { fontWeight: 600 },
                      "&.Mui-selected .MuiListItemText-secondary": { color: "inherit" },
                    }}
                  >
                    <ListItemText
                      primary={thread.title || "Untitled"}
                      secondary={relativeAge(thread.updated_at)}
                      sx={{ display: "flex", alignItems: "center", gap: 1, minWidth: 0, m: 0 }}
                      slotProps={{
                        primary: { noWrap: true, sx: { flex: 1, fontSize: 13.5, letterSpacing: "-0.012em" } },
                        secondary: { "aria-hidden": true, sx: { fontSize: 11.5, color: "text.disabled", fontVariantNumeric: "tabular-nums" } },
                      }}
                    />
                  </ListItemButton>
                ))}
              </Box>
            ))}
          </Box>

          <div className="coast" aria-hidden="true" />
          <Stack direction="row" alignItems="center" sx={{ height: 60, flexShrink: 0, pl: 2.5, pr: 2 }}>
            <DesktopWindowsOutlinedIcon sx={{ color: "primary.main", mr: 1, fontSize: 19 }} />
            <Typography sx={{ fontSize: 13, fontWeight: 600 }}>Kelp VM</Typography>
            <Box sx={{ flex: 1 }} />
            <Tooltip title={`${settledCount} of ${chat.threads.length} threads settled`}>
              <Typography sx={{ fontSize: 12, color: "text.secondary" }}>{settledCount} settled</Typography>
            </Tooltip>
            {hosted && (
              <Box sx={{ p: 1.5 }}>
                <Tooltip title="Sign out">
                  <IconButton
                    size="small"
                    aria-label="Sign out"
                    onClick={() => {
                      viewer.disconnect();
                      void chat.signOut();
                    }}
                  >
                    <LogoutRoundedIcon sx={{ fontSize: 18 }} />
                  </IconButton>
                </Tooltip>
              </Box>
            )}
          </Stack>
        </Stack>
      </Drawer>

      <Box component="main" sx={{ flex: 1, display: "flex", flexDirection: "column", minWidth: 0 }}>
        <Stack
          component="header"
          direction="row"
          alignItems="center"
          spacing={1.5}
          sx={{ px: 3, height: 64, flexShrink: 0, borderBottom: "1px solid", borderColor: "divider" }}
        >
          {!sidebarOpen && <PanelToggle open={false} onClick={() => setSidebarOpen(true)} />}
          <Stack direction="row" alignItems="center" spacing={1.25} sx={{ flex: 1, minWidth: 0 }}>
            <ChatBubbleOutlineRoundedIcon sx={{ color: "text.secondary", fontSize: 19 }} />
            <Typography component="h1" noWrap sx={{ fontSize: 17, fontWeight: 600, letterSpacing: "-0.025em" }}>
              {chat.activeThread?.title ?? "New chat"}
            </Typography>
            {chat.activeId && (
              <Typography variant="caption" noWrap sx={{ flexShrink: 0, color: "text.disabled", display: hosted ? { xs: "none", lg: "block" } : "block" }}>
                {messageCount(chat.messages.length)}
              </Typography>
            )}
          </Stack>
          {hosted && (
            <Tabs
              value={computerOpen ? "computer" : "chat"}
              onChange={(_, value: "chat" | "computer") => {
                if (value === "chat") setComputerPanelOpen(false);
              }}
              sx={{
                minHeight: 34, flexShrink: 0, p: "3px", borderRadius: "10px", bgcolor: tokens.sidebarSurface,
                "& .MuiTabs-indicator": { display: "none" },
                "& .MuiTab-root": { textTransform: "none", minHeight: 30, minWidth: 0, px: 1.5, py: 0, fontSize: 13 },
                "& .Mui-selected": { borderRadius: "7px", bgcolor: "background.paper", boxShadow: tokens.shadow },
              }}
            >
              <Tab value="chat" label="Chat" />
              {hosted && (
                <Tab
                  value="computer"
                  onClick={() => setComputerPanelOpen((open) => !open)}
                  label={
                    <Stack component="span" direction="row" spacing={0.75} alignItems="baseline">
                      <span>Computer</span>
                      <Typography component="span" variant="caption" color="text.secondary" sx={{ fontSize: 11 }}>
                        {buttonStatusLabel(viewer.status)}
                      </Typography>
                    </Stack>
                  }
                />
              )}
            </Tabs>
          )}
          <Stack direction="row" alignItems="center" spacing={1} sx={{ pr: 0.5, flexShrink: 0 }}>
            <Box sx={{ width: 7, height: 7, borderRadius: "50%", bgcolor: live ? tokens.live : "warning.main", boxShadow: live ? `0 0 0 4px ${tokens.live}20` : "none" }} />
            {localMode ? (
              <Typography component="span" aria-label="Local (developer)" variant="caption" color="text.secondary">
                Local · {live ? "Live" : chat.streamState}
              </Typography>
            ) : (
              <Typography variant="caption" color="text.secondary">
                {hosted ? "Hosted" : "Checking"} · {live ? "Live" : chat.streamState}
              </Typography>
            )}
          </Stack>
          <Divider orientation="vertical" sx={{ height: 20 }} />
          <Tooltip title={mode === "dark" ? "Light mode" : "Dark mode"}>
            <IconButton size="small" aria-label="Toggle theme" onClick={toggle}>
              {mode === "dark" ? <LightModeOutlinedIcon fontSize="small" /> : <DarkModeOutlinedIcon fontSize="small" />}
            </IconButton>
          </Tooltip>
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

            <Box
              ref={transcriptRef}
              className="scroll-region"
              onScroll={(event) => {
                const el = event.currentTarget;
                followReply.current = el.scrollHeight - el.scrollTop - el.clientHeight <= 40;
              }}
              sx={{ flex: 1, overflowY: "auto", px: 4, py: 3, scrollbarGutter: "stable both-edges" }}
            >
              {chat.messages.length > 0 ? (
                <Stack spacing={3} sx={{ maxWidth: 732, mx: "auto" }}>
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
                <Stack sx={{ minHeight: "100%", alignItems: "center", justifyContent: "center" }} spacing={2.5}>
                  <KelpTile size={52} />
                  <Typography variant="h4" align="center" sx={{ fontSize: 29, letterSpacing: "-0.04em" }}>
                    What can I help with?
                  </Typography>
                  <Box sx={{ display: "grid", gridTemplateColumns: "repeat(2, minmax(0, 1fr))", gap: 1.5, width: "100%", maxWidth: 596 }}>
                    {SUGGESTIONS.map(({ label, detail, prompt, Icon }) => (
                      <Box
                        component="button"
                        className="suggestion"
                        key={label}
                        disabled={chat.busy}
                        onClick={() => {
                          setDraft(prompt);
                          composerRef.current?.focus();
                        }}
                        sx={{
                          display: "flex", alignItems: "center", gap: 1.5, p: 2, textAlign: "left",
                          borderRadius: "14px", border: "1px solid", borderColor: "divider",
                          color: "text.primary", bgcolor: "background.paper",
                          cursor: chat.busy ? "default" : "pointer",
                          "&:hover:enabled": { borderColor: tokens.focusRing, boxShadow: tokens.shadow },
                          "&:focus-visible": { outline: `2px solid ${tokens.focusRing}` },
                        }}
                      >
                        <Icon sx={{ fontSize: 21, color: "primary.main" }} />
                        <Stack component="span" spacing={0.25}>
                          <Typography component="span" variant="body2" sx={{ fontWeight: 600 }}>{label}</Typography>
                          <Typography component="span" variant="caption" color="text.secondary">{detail}</Typography>
                        </Stack>
                      </Box>
                    ))}
                  </Box>
                </Stack>
              )}
            </Box>

            <Box sx={{ px: 4, pb: 3, pt: 1.5 }}>
              <Stack
                spacing={1.25}
                sx={{
                  maxWidth: 756, mx: "auto", px: 1.5, pt: 1.75, pb: 1.25,
                  border: "1px solid", borderColor: tokens.controlBorder, borderRadius: "19px",
                  bgcolor: "background.paper", boxShadow: tokens.shadow,
                  transition: "border-color 150ms ease, box-shadow 150ms ease",
                  "&:focus-within": {
                    borderColor: tokens.focusRing,
                    boxShadow: `0 0 0 3px ${tokens.focusRing}1A, ${tokens.shadow}`,
                  },
                }}
              >
                <InputBase
                  inputRef={composerRef}
                  inputProps={{ "aria-label": "Message Kelp" }}
                  value={draft}
                  onChange={(event) => setDraft(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent?.isComposing) {
                      event.preventDefault();
                      submit();
                    }
                  }}
                  placeholder={chat.activeId ? "Ask Kelp…" : "Start a new chat first"}
                  disabled={!chat.activeId}
                  multiline
                  maxRows={6}
                  sx={{
                    px: 0.75, py: 0, fontSize: 15, lineHeight: "24px",
                    "& textarea::placeholder": { color: "text.disabled", opacity: 1 },
                  }}
                />
                <Stack direction="row" alignItems="center" spacing={0.75}>
                  <Tooltip title="Attachments are unavailable">
                    <span>
                      <IconButton size="small" aria-label="Attach a file" disabled>
                        <AttachFileRoundedIcon sx={{ fontSize: 20, transform: "rotate(36deg)" }} />
                      </IconButton>
                    </span>
                  </Tooltip>
                  <Divider orientation="vertical" sx={{ height: 16 }} />
                  <Tooltip title="Screen access isn’t connected yet">
                    <Button size="small" aria-disabled startIcon={<DesktopWindowsOutlinedIcon />} sx={toolStyle}>
                      Screen
                    </Button>
                  </Tooltip>
                  <Tooltip title="Voice isn’t connected yet">
                    <Button size="small" aria-disabled startIcon={<MicNoneRoundedIcon />} sx={toolStyle}>
                      Voice
                    </Button>
                  </Tooltip>
                  <Box sx={{ flex: 1 }} />
                  {chat.busy && !chat.lifecyclePending ? (
                    <IconButton
                      aria-label="Stop"
                      disabled={chat.actionsBlocked}
                      onClick={() => void chat.stop()}
                      sx={sendStyle}
                    >
                      <StopRoundedIcon />
                    </IconButton>
                  ) : (
                    <IconButton
                      aria-label="Send"
                      title="Send (Enter)"
                      onClick={submit}
                      disabled={!canSend}
                      sx={sendStyle}
                    >
                      <ArrowUpwardRoundedIcon sx={{ fontSize: 22 }} />
                    </IconButton>
                  )}
                </Stack>
              </Stack>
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
  const failed = isFailedReply(message);
  // A message can carry only tool, approval, or artifact blocks — no text — so
  // "thinking…" is only right when there is genuinely nothing to render yet.
  const renderable =
    message.blocks.some((block) => (block.type === "text" ? Boolean(block.text) : true)) ||
    (message.sources?.length ?? 0) > 0;
  const time = messageTime(message);
  return (
    <Box
      className="message-row"
      sx={{ display: "flex", flexDirection: mine ? "row-reverse" : "row", alignItems: "flex-start", gap: 1.5 }}
    >
      {mine ? (
        <Avatar sx={{ width: 34, height: 34, bgcolor: "var(--kelp-inline-code-surface)", color: "text.secondary" }}>
          <PersonOutlineRoundedIcon sx={{ fontSize: 21 }} />
        </Avatar>
      ) : <KelpTile size={34} />}
      <Box sx={{ minWidth: 0, maxWidth: mine ? "min(78%, 580px)" : "100%", flex: mine ? "0 1 auto" : 1 }}>
        <Stack direction={mine ? "row-reverse" : "row"} spacing={1} alignItems="center" sx={{ height: 26, mb: 0.75 }}>
          <Typography sx={{ fontSize: 14, fontWeight: 600 }}>
            {mine ? "You" : "Kelp"}
          </Typography>
          {time && <Typography sx={{ fontSize: 11.5, color: "text.disabled" }}>{time}</Typography>}
        </Stack>
        <Box sx={mine ? {
          px: 2, py: 1.125, borderRadius: "15px 4px 15px 15px", bgcolor: "var(--kelp-user-surface)",
        } : undefined}>
          {renderable ? (
            <MessageBody message={message} onDecide={onDecide} computer={computer} />
          ) : (
            <MessagePlaceholder message={message} />
          )}
          {failed && onRetry && message.turn_id ? (
            <Button
              size="small"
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
    </Box>
  );
}
