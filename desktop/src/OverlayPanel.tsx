import { useEffect, useRef, useState } from "react";
import {
  Box,
  Button,
  Dialog,
  DialogActions,
  DialogContent,
  DialogContentText,
  DialogTitle,
  IconButton,
  InputBase,
  Paper,
  Stack,
  Typography,
} from "@mui/material";
import ArrowUpwardRoundedIcon from "@mui/icons-material/ArrowUpwardRounded";
import KeyboardArrowDownRoundedIcon from "@mui/icons-material/KeyboardArrowDownRounded";
import MicRoundedIcon from "@mui/icons-material/MicRounded";
import OpenInFullRoundedIcon from "@mui/icons-material/OpenInFullRounded";
import OpenInNewRoundedIcon from "@mui/icons-material/OpenInNewRounded";
import ScreenshotMonitorRoundedIcon from "@mui/icons-material/ScreenshotMonitorRounded";
import StopRoundedIcon from "@mui/icons-material/StopRounded";

import { MessageBody, MessagePlaceholder } from "./Blocks";
import { type Message } from "./bridge";
import { useChat, useChatDraft } from "./useChat";
import { hideOverlay, onOverlayFocus, openFullApp, resizeOverlay } from "./tauri";

// The window is exactly this wide in both states; only the height changes.
const WIDTH = 400;
const COMPACT = { width: WIDTH, height: 76 };
const EXPANDED = { width: WIDTH, height: 440 };

export default function OverlayPanel() {
  const chat = useChat();
  const [expanded, setExpanded] = useState(false);
  const { draft, setDraft, submitDraft } = useChatDraft(chat);
  const [screenNote, setScreenNote] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  const hosted = chat.mode === "hosted";
  const ready = chat.phase === "ready";
  // Sign-in is a hosted workflow. Local and unconfirmed modes have no bearer to
  // enter, so they must never be described as "signed out": they get neutral
  // connecting/unavailable copy instead.
  const signInRequired = hosted && chat.phase === "signed-out";
  const placeholder = ready
    ? "Ask Kelp…"
    : signInRequired
      ? "Sign in from the full app"
      : chat.phase === "loading"
        ? "Connecting…"
        : "Kelp is unavailable";
  // Approvals are hosted-only. Passing the callback on Local/unknown would put
  // actionable Approve/Deny buttons on a stale card even though the bridge
  // refuses the decision.
  const decide = hosted && !chat.actionsBlocked && !chat.lifecyclePending ? chat.decide : undefined;

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  // Being summoned always resets to the compact bar: Rust has already resized
  // the window, so the React state has to follow. Hiding is Rust's job — it can
  // tell whether the orb took focus, which avoids the hide/re-show race. The
  // summon also re-checks the session, so a sign-in done in the full app lands
  // here without restarting the overlay.
  useEffect(
    () =>
      onOverlayFocus((focused) => {
        if (!focused) return;
        setExpanded(false);
        void chat.recoverOnFocus({ resumeHosted: true });
      }),
    [chat.recoverOnFocus],
  );

  // Continue the most recent conversation so history is there when the panel
  // opens. A brand-new thread is only created once the user actually sends.
  useEffect(() => {
    if (!ready || chat.actionsBlocked || chat.activeId || chat.creating) return;
    const latest = chat.threads[0];
    if (!latest) return;
    void chat.openThread(latest.id);
  }, [ready, chat.actionsBlocked, chat.activeId, chat.creating, chat.threads, chat.openThread]);

  function collapse() {
    setExpanded(false);
    void resizeOverlay(COMPACT.width, COMPACT.height);
  }

  useEffect(() => {
    function onKey(event: KeyboardEvent) {
      if (event.key !== "Escape") return;
      if (screenNote) {
        setScreenNote(false);
        return;
      }
      if (expanded) {
        collapse();
        return;
      }
      void hideOverlay();
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [expanded, screenNote]);

  function expand() {
    if (expanded) {
      void openFullApp();
      return;
    }
    setExpanded(true);
    void resizeOverlay(EXPANDED.width, EXPANDED.height);
  }

  const canSend = ready && !chat.actionsBlocked && Boolean(draft.trim()) && !chat.busy && !chat.dispatchPending &&
    Boolean(chat.sendTarget || chat.emptyCreateTarget);

  function send() {
    if (!canSend || (!chat.sendTarget && !chat.isCurrentEmptyTarget(chat.emptyCreateTarget))) return;
    if (!expanded) expand();
    void submitDraft(chat.sendTarget, chat.emptyCreateTarget);
  }

  return (
    <Box
      sx={{
        height: "100%",
        boxSizing: "border-box",
        p: "6px",
        display: "flex",
        flexDirection: "column",
        gap: "8px",
        background: "transparent",
      }}
    >
      <Paper
        elevation={6}
        sx={{
          display: "flex",
          alignItems: "center",
          gap: 0.5,
          height: 64,
          px: 1,
          borderRadius: "20px",
          border: "1px solid var(--kelp-control-border)",
          flexShrink: 0,
        }}
      >
        <InputBase
          inputRef={inputRef}
          value={draft}
          onChange={(event) => setDraft(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Enter" && !event.shiftKey) {
              event.preventDefault();
              send();
            }
          }}
          placeholder={placeholder}
          disabled={!ready}
          sx={{ flex: 1, fontSize: 15, px: 1, minWidth: 0 }}
        />
        <IconButton
          size="small"
          title="Screen access — not wired yet"
          aria-label="Screen access — not wired yet"
          onClick={() => setScreenNote(true)}
        >
          <ScreenshotMonitorRoundedIcon fontSize="small" />
        </IconButton>
        <IconButton
          size="small"
          title="Voice — not wired yet"
          aria-label="Voice — not wired yet"
        >
          <MicRoundedIcon fontSize="small" />
        </IconButton>
        <IconButton
          size="small"
          title={expanded ? "Open the full app" : "Expand"}
          onClick={expand}
          aria-label={expanded ? "Open the full app" : "Expand"}
        >
          {expanded ? (
            <OpenInNewRoundedIcon fontSize="small" />
          ) : (
            <OpenInFullRoundedIcon fontSize="small" />
          )}
        </IconButton>
        {chat.lifecyclePending && !expanded && (
          <Button
            size="small"
            onClick={() => void chat.recover()}
            sx={{ minWidth: 0, px: 1, flexShrink: 0 }}
          >
            Retry
          </Button>
        )}
        {chat.busy && !chat.lifecyclePending ? (
          <IconButton
            size="small"
            aria-label="Stop"
            disabled={chat.actionsBlocked}
            onClick={() => void chat.stop()}
            sx={{ bgcolor: "action.hover" }}
          >
            <StopRoundedIcon fontSize="small" />
          </IconButton>
        ) : (
          <IconButton
            size="small"
            aria-label="Send"
            onClick={send}
            disabled={!canSend}
            sx={{
              bgcolor: "primary.main",
              borderRadius: "50%",
              color: "primary.contrastText",
              "&:hover": { bgcolor: "primary.dark" },
              "&.Mui-disabled": { bgcolor: "action.hover" },
            }}
          >
            <ArrowUpwardRoundedIcon fontSize="small" />
          </IconButton>
        )}
      </Paper>

      {expanded && (
        <Paper
          elevation={6}
          sx={{
            flex: 1,
            minHeight: 0,
            display: "flex",
            flexDirection: "column",
            borderRadius: "18px",
            border: "1px solid var(--kelp-control-border)",
            overflow: "hidden",
          }}
        >
          <Stack
            direction="row"
            alignItems="center"
            // py:0.5 (4px) left the title and the collapse chevron sitting on
            // the panel's rounded corner; 8px gives the header real room.
            sx={{ px: 2, py: 1, borderBottom: "1px solid var(--kelp-hairline-border)" }}
          >
            <Typography
              variant="caption"
              sx={{
                flex: 1,
                fontWeight: 600,
                fontSize: 16,
                letterSpacing: "-0.03em",
                color: "primary.main",
              }}
            >
              Kelp
            </Typography>
            <IconButton
              size="small"
              onClick={collapse}
              title="Collapse"
              aria-label="Collapse"
            >
              <KeyboardArrowDownRoundedIcon fontSize="small" />
            </IconButton>
          </Stack>

          {!ready ? (
            <Stack sx={{ flex: 1, p: 2 }} spacing={1.5} justifyContent="center">
              <Typography variant="body2" color="text.secondary">
                {chat.phase === "loading"
                  ? "Connecting to the Kelp server…"
                  : signInRequired
                    ? "Sign in from the full app to chat here."
                    : chat.failure?.message ?? "Kelp is unavailable right now."}
              </Typography>
              {chat.phase === "error" && (
                <Button
                  size="small"
                  variant="outlined"
                  sx={{ mb: 1 }}
                  onClick={() => void chat.recover()}
                >
                  Retry
                </Button>
              )}
              <Button
                size="small"
                variant="contained"
                startIcon={<OpenInNewRoundedIcon />}
                onClick={() => void openFullApp()}
              >
                Open full app
              </Button>
            </Stack>
          ) : (
            <Box sx={{ flex: 1, minHeight: 0, overflowY: "auto", px: 2, py: 1.5 }}>
              {chat.lifecyclePending && !chat.failure && (
                <Stack direction="row" alignItems="center" spacing={1} sx={{ mb: 1 }}>
                  <Typography variant="body2" color="text.secondary">
                    Waiting for the live turn to catch up.
                  </Typography>
                  <Button size="small" onClick={() => void chat.recover()}>Retry</Button>
                </Stack>
              )}
              {(chat.failure || (!chat.lifecyclePending && chat.needsReconnect)) && (
                <Stack direction="row" alignItems="center" spacing={1}>
                  <Typography variant="body2" color="error">
                    {chat.failure?.message ?? "The live stream dropped."}
                  </Typography>
                  <Button size="small" onClick={() => void chat.recover()}>Retry</Button>
                </Stack>
              )}
              {chat.messages.length === 0 ? (
                <Typography variant="body2" color="text.secondary">
                  Ask anything — I'll pick it up from wherever we left off.
                </Typography>
              ) : (
                <Stack spacing={1.5}>
                  {chat.messages.map((message) => (
                    <MessageBubble key={message.id} message={message} onDecide={decide} />
                  ))}
                </Stack>
              )}
            </Box>
          )}

          <Stack
            direction="row"
            sx={{ px: 2, py: 1, borderTop: "1px solid var(--kelp-hairline-border)" }}
          >
            <Button
              size="small"
              startIcon={<OpenInNewRoundedIcon />}
              onClick={() => void openFullApp()}
            >
              Open full app
            </Button>
          </Stack>
        </Paper>
      )}

      <Dialog open={screenNote} onClose={() => setScreenNote(false)} maxWidth="xs">
        <DialogTitle>Screen access isn’t connected yet</DialogTitle>
        <DialogContent>
          <DialogContentText>
            When this lands, pressing it will take a single screenshot and
            attach it to your message — one frame, only when you ask. Nothing is
            captured in the background.
          </DialogContentText>
        </DialogContent>
        <DialogActions>
          <Button onClick={() => setScreenNote(false)}>Got it</Button>
        </DialogActions>
      </Dialog>
    </Box>
  );
}

function MessageBubble({
  message,
  onDecide,
}: {
  message: Message;
  onDecide?: (id: string, decision: "approve" | "deny") => void;
}) {
  const mine = message.role === "user";
  const renderable =
    message.blocks.some((block) => (block.type === "text" ? Boolean(block.text) : true)) ||
    (message.sources?.length ?? 0) > 0;
  return (
    <Box
      sx={{
        alignSelf: mine ? "flex-end" : "flex-start",
        maxWidth: mine ? "88%" : "100%",
        minWidth: 0,
        px: 1.5,
        py: 1,
        borderRadius: "14px 4px 14px 14px",
        background: mine ? "var(--kelp-user-surface)" : "transparent",
      }}
    >
      {renderable ? (
        <MessageBody message={message} onDecide={onDecide} />
      ) : (
        <MessagePlaceholder message={message} />
      )}
    </Box>
  );
}
