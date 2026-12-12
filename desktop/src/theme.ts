import { createTheme } from "@mui/material/styles";

import { TOKENS, type KelpTokens, type ThemeMode } from "./tokens";

declare module "@mui/material/styles" {
  interface Theme {
    kelp: KelpTokens;
  }
  interface ThemeOptions {
    kelp?: KelpTokens;
  }
}

function createKelpTheme(mode: ThemeMode) {
  const kelp = TOKENS[mode];
  return createTheme({
    palette: {
      mode,
      background: { default: kelp.appBackground, paper: kelp.raisedSurface },
      primary: { main: kelp.accent, contrastText: kelp.accentContrast },
      text: {
        primary: kelp.textPrimary,
        secondary: kelp.textSecondary,
        disabled: kelp.textMuted,
      },
      divider: kelp.hairlineBorder,
      action: {
        hover: mode === "dark" ? "rgba(255,255,255,0.06)" : "rgba(16,89,83,0.06)",
        selected: kelp.selectedRowSurface,
      },
    },
    kelp,
    shape: { borderRadius: 9 },
    typography: {
      fontSize: 14,
      body1: { fontSize: 15, lineHeight: 1.6, letterSpacing: "-0.012em" },
      body2: { fontSize: 14, lineHeight: 1.5, letterSpacing: "-0.01em" },
      caption: { fontSize: 12, lineHeight: 1.5 },
      button: { letterSpacing: "-0.01em" },
      fontFamily:
        '"Inter", "Lato", -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif',
      h4: { fontWeight: 600, letterSpacing: "-0.02em" },
      h5: { fontWeight: 600, letterSpacing: "-0.02em" },
      h6: { fontWeight: 600 },
    },
    components: {
      MuiButtonBase: {
        defaultProps: { disableRipple: true },
        styleOverrides: {
          root: { "&.Mui-focusVisible": { outline: `2px solid ${kelp.focusRing}`, outlineOffset: 2 } },
        },
      },
      MuiIconButton: {
        styleOverrides: { root: { color: kelp.textSecondary, borderRadius: 8 } },
      },
      MuiTooltip: {
        styleOverrides: { tooltip: { fontSize: 12, borderRadius: 7, padding: "5px 9px" } },
      },
      MuiDialog: {
        styleOverrides: { paper: { borderRadius: 18, boxShadow: kelp.shadow } },
      },
      MuiDialogActions: { styleOverrides: { root: { padding: "8px 24px 20px" } } },
      MuiButton: {
        defaultProps: { disableElevation: true },
        styleOverrides: { root: { textTransform: "none", fontWeight: 600 } },
      },
      MuiPaper: {
        styleOverrides: { root: { backgroundImage: "none" } },
      },
      MuiCssBaseline: {
        styleOverrides: {
          "html, body, #root": { height: "100%" },
          "::selection": { background: kelp.focusRing + "40" },
          "strong, b": { fontWeight: 600 },
          body: {
            margin: 0,
            backgroundColor: kelp.appBackground,
            color: kelp.textPrimary,
          },
        },
      },
    },
  });
}

/** Both themes share every token name and differ only in value. */
export const themes: Record<ThemeMode, ReturnType<typeof createKelpTheme>> = {
  light: createKelpTheme("light"),
  dark: createKelpTheme("dark"),
};

/** Back-compat alias for entries that have not opted into the switch yet. */
export const theme = themes.light;
