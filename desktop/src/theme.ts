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
        hover: mode === "dark" ? "rgba(255,255,255,0.06)" : "rgba(25,24,23,0.05)",
        selected: kelp.selectedRowSurface,
      },
    },
    kelp,
    shape: { borderRadius: 6 },
    typography: {
      fontSize: 14,
      body1: { fontSize: 14, lineHeight: 1.6 },
      body2: { fontSize: 13, lineHeight: 1.45 },
      fontFamily:
        '"Inter", "Lato", -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif',
      h4: { fontFamily: 'Georgia, "Times New Roman", serif', fontWeight: 400, letterSpacing: "-0.035em" },
      h5: { fontWeight: 600, letterSpacing: "-0.02em" },
      h6: { fontWeight: 600 },
    },
    components: {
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
