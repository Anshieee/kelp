// The first-run setup and recovery window (#83). It renders whatever the
// shell reports through a SetupDriver and sends back one of four actions.
// What may be offered lives in setup.ts; when it may be sent lives in
// useSetup.ts. This file only lays it out, so it can be rendered in tests
// against any driver, with no shell.

import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import CircularProgress from "@mui/material/CircularProgress";
import Paper from "@mui/material/Paper";
import Stack from "@mui/material/Stack";
import Typography from "@mui/material/Typography";
import CheckCircleRoundedIcon from "@mui/icons-material/CheckCircleRounded";
import RadioButtonUncheckedRoundedIcon from "@mui/icons-material/RadioButtonUncheckedRounded";

import { setupView } from "./setup";
import type { SetupDriver } from "./setupDriver";
import { useSetup } from "./useSetup";

export default function SetupScreen({ driver, pollMs }: { driver: SetupDriver; pollMs?: number }) {
  const { status, pending, act } = useSetup(driver, pollMs);
  const view = setupView(status);
  const failed = status?.phase === "failed";
  const choosing = status?.phase === "choose";
  const waiting = status === null || status.phase === "ready";

  return (
    <Box
      sx={{
        minHeight: "100%",
        display: "flex",
        alignItems: "center",
        justifyContent: "center",
        bgcolor: "background.default",
        p: 3,
      }}
    >
      <Paper variant="outlined" sx={{ width: "100%", maxWidth: 420, p: 3.5 }}>
        <Stack spacing={2.5} aria-live="polite">
          <Typography variant="h5" component="h1">
            {view.title}
          </Typography>

          {failed ? (
            <Alert severity="error">{view.body}</Alert>
          ) : (
            <Typography color="text.secondary">{view.body}</Typography>
          )}

          {view.steps && (
            <Stack component="ol" spacing={1.25} sx={{ listStyle: "none", m: 0, p: 0 }}>
              {view.steps.map(({ step, label, state }) => (
                <Stack
                  key={step}
                  component="li"
                  direction="row"
                  spacing={1.25}
                  alignItems="center"
                  aria-current={state === "active" ? "step" : undefined}
                >
                  {/* One fixed slot so the labels line up whichever icon shows. */}
                  <Box sx={{ width: 20, height: 20, display: "grid", placeItems: "center", flexShrink: 0 }}>
                    {state === "done" ? (
                      <CheckCircleRoundedIcon fontSize="small" color="primary" />
                    ) : state === "active" ? (
                      <CircularProgress size={16} thickness={5} />
                    ) : (
                      <RadioButtonUncheckedRoundedIcon fontSize="small" sx={{ color: "text.disabled" }} />
                    )}
                  </Box>
                  <Typography color={state === "pending" ? "text.secondary" : "text.primary"}>
                    {label}
                  </Typography>
                </Stack>
              ))}
            </Stack>
          )}

          {waiting && (
            <Stack direction="row" spacing={1.5} alignItems="center">
              <CircularProgress size={18} />
              <Typography color="text.secondary">
                {status === null ? "Starting Kelp…" : "Opening Kelp…"}
              </Typography>
            </Stack>
          )}

          {view.actions.length > 0 && (
            // The first-run choice stacks full-width so neither option reads
            // as fine print; recovery keeps the usual right-aligned row.
            <Stack
              direction={choosing ? "column" : "row"}
              spacing={1}
              justifyContent="flex-end"
              useFlexGap
            >
              {view.actions.map(({ action, label }, index) => (
                <Button
                  key={action}
                  fullWidth={choosing}
                  variant={
                    index === 0 && action !== "quit"
                      ? "contained"
                      : choosing && action === "hosted"
                        ? "outlined"
                        : "text"
                  }
                  color={action === "quit" ? "inherit" : "primary"}
                  // Quit stays live while another action is pending; it only
                  // locks once Quit itself has been sent.
                  disabled={action === "quit" ? pending === "quit" : pending !== null}
                  onClick={() => act(action)}
                >
                  {label}
                </Button>
              ))}
            </Stack>
          )}
        </Stack>
      </Paper>
    </Box>
  );
}
