import { TOKENS, tokenVarName, type KelpTokens, type ThemeMode } from "./tokens";

const THEME_STORAGE_KEY = "kelp.theme.v1";

export function systemPrefersDark(): boolean {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") return false;
  return window.matchMedia("(prefers-color-scheme: dark)").matches === true;
}

/** Stored choice for this profile, else the OS preference, else light. */
export function readThemeMode(): ThemeMode {
  try {
    const stored = window.localStorage.getItem(THEME_STORAGE_KEY);
    if (stored === "light" || stored === "dark") return stored;
  } catch {
    // Storage can be unavailable; the OS preference still decides.
  }
  return systemPrefersDark() ? "dark" : "light";
}

export function writeThemeMode(mode: ThemeMode): void {
  try {
    window.localStorage.setItem(THEME_STORAGE_KEY, mode);
  } catch {
    // A launch without storage still keeps the choice for this run.
  }
}

/** Publish the semantic palette as CSS variables for the plain-CSS surfaces. */
export function applyDocumentTheme(mode: ThemeMode): void {
  if (typeof document === "undefined") return;
  const root = document.documentElement;
  root.dataset.theme = mode;
  root.style.colorScheme = mode;
  for (const [name, value] of Object.entries(TOKENS[mode]) as [keyof KelpTokens, string][]) {
    root.style.setProperty(tokenVarName(name), value);
  }
}

export function initThemeMode(): ThemeMode {
  const mode = readThemeMode();
  applyDocumentTheme(mode);
  return mode;
}
