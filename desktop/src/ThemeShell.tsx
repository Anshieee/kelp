import {
  createContext,
  useCallback,
  useContext,
  useLayoutEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import CssBaseline from "@mui/material/CssBaseline";
import { ThemeProvider } from "@mui/material/styles";

import { themes } from "./theme";
import { applyDocumentTheme, readThemeMode, writeThemeMode } from "./themeMode";
import { TOKENS, type KelpTokens, type ThemeMode } from "./tokens";

interface KelpThemeValue {
  mode: ThemeMode;
  tokens: KelpTokens;
  setMode: (mode: ThemeMode) => void;
  toggle: () => void;
}

const KelpThemeContext = createContext<KelpThemeValue | null>(null);

export function useKelpTheme(): KelpThemeValue {
  const value = useContext(KelpThemeContext);
  if (!value) throw new Error("useKelpTheme must be used inside ThemeShell");
  return value;
}

export function ThemeShell({ children, baseline = true }: { children: ReactNode; baseline?: boolean }) {
  const [mode, setModeState] = useState<ThemeMode>(() => readThemeMode());

  useLayoutEffect(() => {
    applyDocumentTheme(mode);
  }, [mode]);

  const setMode = useCallback((next: ThemeMode) => {
    writeThemeMode(next);
    setModeState(next);
  }, []);
  const toggle = useCallback(() => {
    setModeState((current) => {
      const next: ThemeMode = current === "dark" ? "light" : "dark";
      writeThemeMode(next);
      return next;
    });
  }, []);

  const value = useMemo<KelpThemeValue>(
    () => ({ mode, tokens: TOKENS[mode], setMode, toggle }),
    [mode, setMode, toggle],
  );

  return (
    <KelpThemeContext.Provider value={value}>
      <ThemeProvider theme={themes[mode]}>
        {baseline ? <CssBaseline /> : null}
        {children}
      </ThemeProvider>
    </KelpThemeContext.Provider>
  );
}
