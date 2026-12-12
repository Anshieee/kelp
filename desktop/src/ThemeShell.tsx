import { useLayoutEffect, type ReactNode } from "react";
import CssBaseline from "@mui/material/CssBaseline";
import { ThemeProvider } from "@mui/material/styles";

import { themes } from "./theme";
import { applyDocumentTheme } from "./themeMode";
import { useThemeMode } from "./useThemeMode";

export function ThemeShell({ children, baseline = true }: { children: ReactNode; baseline?: boolean }) {
  const { mode } = useThemeMode();
  useLayoutEffect(() => applyDocumentTheme(mode), [mode]);

  return (
    <ThemeProvider theme={themes[mode]}>
      {baseline ? <CssBaseline /> : null}
      {children}
    </ThemeProvider>
  );
}
