import { useEffect, useMemo, useRef, useState } from "react";
import {
  Alert,
  Avatar,
  Box,
  Button,
  Chip,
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
import ArrowUpwardRoundedIcon from "@mui/icons-material/ArrowUpwardRounded";
import AttachFileRoundedIcon from "@mui/icons-material/AttachFileRounded";
import ChevronRightRoundedIcon from "@mui/icons-material/ChevronRightRounded";
import CloudRoundedIcon from "@mui/icons-material/CloudRounded";
import EditRoundedIcon from "@mui/icons-material/EditRounded";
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

export default function App() {
  const chat = useChat();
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
    if (canSend) void submitDraft(chat.sendTarget);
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
            borderRight: "1px solid rgba(25,24,23,0.08)",
            background: "#F6F3EC",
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
                sx={{ color: "text.primary" }}
              >
                <EditRoundedIcon fontSize="small" />
              </IconButton>
            </span>
          </Tooltip>
        </Stack>

        <Box sx={{ px: 1.5, pb: 1.25 }}>
          <Box
            sx={{
              display: "flex",
              alignItems: "center",
              gap: 0.75,
              height: 32,
              px: 1,
              borderRadius: "9px",
              bgcolor: "background.paper",
              border: "1px solid",
              borderColor: "divider",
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
            <IconButton size="small" aria-label="Filter conversations" sx={{ p: 0.25, color: "text.secondary" }}>
              <TuneRoundedIcon sx={{ fontSize: 15 }} />
            </IconButton>
          </Box>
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
                <Box sx={{ width: 6, height: 6, borderRadius: "50%", bgcolor: "primary.main" }} />
                <Typography sx={{ fontSize: 12, fontWeight: 600, color: "text.primary" }}>
                  Kelp
                </Typography>
                <Box sx={{ flex: 1 }} />
                <Typography sx={{ fontSize: 11, color: "text.secondary" }}>
                  {relativeAge(visibleThreads[0]?.updated_at)}
                </Typography>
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
                      py: 0.6,
                      mb: 0.25,
                      borderRadius: "10px",
                      cursor: chat.actionsBlocked ? "default" : "pointer",
                      bgcolor: active ? "background.paper" : "transparent",
                      border: "1px solid",
                      borderColor: active ? "divider" : "transparent",
                      boxShadow: active ? "0 1px 2px rgba(16,24,40,0.07)" : "none",
                      "&:hover": { bgcolor: active ? "background.paper" : "action.hover" },
                    }}
                  >
                    <Stack direction="row" alignItems="center" spacing={0.75}>
                      <Box
                        sx={{
                          width: 6,
                          height: 6,
                          borderRadius: "50%",
                          flexShrink: 0,
                          bgcolor: active ? "primary.main" : "text.disabled",
                        }}
                      />
                      <Typography noWrap sx={{ fontSize: 13, color: "text.primary", flex: 1 }}>
                        {thread.title || "Untitled"}
                      </Typography>
                    </Stack>
                    <Stack direction="row" alignItems="center" spacing={0.4} sx={{ pl: 1.75, mt: 0.2 }}>
                      <CloudRoundedIcon sx={{ fontSize: 12, color: "text.secondary" }} />
                      <Typography sx={{ fontSize: 10.5, color: "text.secondary" }}>Kelp VM</Typography>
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
              sx={{ color: "text.secondary" }}
            >
              <SettingsRoundedIcon sx={{ fontSize: 16 }} />
            </IconButton>
          </Tooltip>
          <Tooltip title="More">
            <IconButton size="small" aria-label="More" sx={{ color: "text.secondary" }}>
              <MoreHorizRoundedIcon sx={{ fontSize: 16 }} />
            </IconButton>
          </Tooltip>
        </Stack>
      </Drawer>

      <Box sx={{ flex: 1, display: "flex", flexDirection: "column", minWidth: 0 }}>
        <Stack
          direction="row"
          alignItems="center"
          spacing={1}
          sx={{ px: 3, py: 1.5, borderBottom: "1px solid rgba(25,24,23,0.08)" }}
        >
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
          {!computerOpen ? (
            <Typography variant="subtitle1" noWrap sx={{ flex: 1, fontWeight: 600 }}>
              {chat.activeThread?.title ?? "New chat"}
            </Typography>
          ) : (
            <Box sx={{ flex: 1 }} />
          )}
          {localMode && (
            <Chip size="small" variant="outlined" label="Local (developer)" />
          )}
          {!computerOpen && (
            <>
              <Typography variant="caption" color="text.secondary">
                {chat.streamState === "open" ? "live" : chat.streamState}
              </Typography>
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

        <Box sx={{ flex: 1, overflowY: "auto", px: 3, py: 3 }}>
          {chat.messages.length > 0 ? (
            <Stack spacing={2.5} sx={{ maxWidth: 760, mx: "auto" }}>
              {chat.messages.map((message) => (
                <MessageRow
                  key={message.id}
                  message={message}
                  onDecide={hosted && !chat.actionsBlocked && !chat.lifecyclePending ? chat.decide : undefined}
                  computer={computerCards}
                />
              ))}
            </Stack>
          ) : (
            <Stack sx={{ height: "100%", alignItems: "center", justifyContent: "center" }} spacing={3}>
              <Typography variant="h4" align="center">
                What can I help with?
              </Typography>
              <Stack
                direction="row"
                useFlexGap
                flexWrap="wrap"
                justifyContent="center"
                spacing={1}
                sx={{ maxWidth: 620 }}
              >
                {SUGGESTIONS.map((suggestion) => (
                  <Chip
                    key={suggestion}
                    label={suggestion}
                    variant="outlined"
                    disabled={!chat.activeId || chat.busy}
                    onClick={() => {
                      setDraft(suggestion);
                    }}
                  />
                ))}
              </Stack>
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
              border: "1px solid rgba(25,24,23,0.12)",
              borderRadius: 4,
              px: 1.5,
              py: 1,
              background: "#FFFFFF",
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
                    ? `Ask Kelp… e.g. ${SUGGESTIONS[0]}`
                    : "Ask Kelp…"
                  : "Start a new chat first"
              }
              disabled={!chat.activeId}
              multiline
              maxRows={6}
              sx={{ flex: 1, py: 0.75 }}
            />
            <Tooltip title="Screen access — not wired yet">
              <IconButton size="small">
                <ScreenshotMonitorRoundedIcon fontSize="small" />
              </IconButton>
            </Tooltip>
            <Tooltip title="Voice — not wired yet">
              <IconButton size="small">
                <MicRoundedIcon fontSize="small" />
              </IconButton>
            </Tooltip>
            {chat.busy && !chat.lifecyclePending ? (
              <IconButton
                size="small"
                aria-label="Stop"
                disabled={chat.actionsBlocked}
                onClick={() => void chat.stop()}
                sx={{ background: "rgba(25,24,23,0.08)" }}
              >
                <StopRoundedIcon fontSize="small" />
              </IconButton>
            ) : (
              <IconButton
                size="small"
                aria-label="Send"
                onClick={submit}
                disabled={!canSend}
                sx={{
                  background: "primary.main",
                  color: "primary.contrastText",
                  "&:hover": { background: "primary.dark" },
                  "&.Mui-disabled": { background: "rgba(25,24,23,0.08)" },
                }}
              >
                <ArrowUpwardRoundedIcon fontSize="small" />
              </IconButton>
            )}
          </Stack>

          {chat.turnStatus &&
            ["error", "stopped", "interrupted"].includes(chat.turnStatus) && (
              <Stack direction="row" justifyContent="center" sx={{ mt: 1 }}>
                <Button
                  size="small"
                  startIcon={<ReplayRoundedIcon />}
                  disabled={!chat.sendTarget || chat.dispatchPending}
                  onClick={() => void chat.retry()}
                >
                  Try again
                </Button>
              </Stack>
            )}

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
  computer,
}: {
  message: Message;
  onDecide?: (id: string, decision: "approve" | "deny") => void;
  computer?: ComputerCardHost;
}) {
  const mine = message.role === "user";
  // A message can carry only tool, approval, or artifact blocks — no text — so
  // "thinking…" is only right when there is genuinely nothing to render yet.
  const renderable =
    message.blocks.some((block) => (block.type === "text" ? Boolean(block.text) : true)) ||
    (message.sources?.length ?? 0) > 0;
  return (
    <Stack direction={mine ? "row-reverse" : "row"} spacing={1.5} alignItems="flex-start">
      <Avatar
        sx={{
          width: 30,
          height: 30,
          bgcolor: mine ? "rgba(25,24,23,0.08)" : "primary.main",
          color: mine ? "text.primary" : "primary.contrastText",
        }}
      >
        {mine ? "A" : <SmartToyRoundedIcon sx={{ fontSize: 18 }} />}
      </Avatar>
      <Box
        sx={{
          maxWidth: "76%",
          px: 2,
          py: 1.25,
          borderRadius: 3,
          background: mine ? "rgba(214,232,216,0.7)" : "transparent",
        }}
      >
        {renderable ? (
          <MessageBody message={message} onDecide={onDecide} computer={computer} />
        ) : (
          <MessagePlaceholder message={message} />
        )}
      </Box>
    </Stack>
  );
}
