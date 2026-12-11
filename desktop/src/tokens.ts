/**
 * The one semantic palette. Components read these names, never raw colours,
 * and the same names become CSS custom properties for the non-MUI setup
 * surface. Both modes are designed from the same set; the contrast targets for
 * secondary and muted text are at least 4.5:1 on the app and raised surfaces.
 */
export type ThemeMode = "light" | "dark";

export interface KelpTokens {
  appBackground: string;
  raisedSurface: string;
  sidebarSurface: string;
  hairlineBorder: string;
  textPrimary: string;
  textSecondary: string;
  textMuted: string;
  accent: string;
  accentContrast: string;
  selectedRowSurface: string;
  focusRing: string;
  codeSurface: string;
  codeBorder: string;
  codeText: string;
  inlineCodeSurface: string;
}

export const TOKENS: Record<ThemeMode, KelpTokens> = {
  light: {
    appBackground: "#FAF8F3",
    raisedSurface: "#FFFFFF",
    sidebarSurface: "#F1EDE4",
    hairlineBorder: "rgba(25,24,23,0.14)",
    textPrimary: "#1B1916",
    textSecondary: "#565149",
    textMuted: "#6F685D",
    accent: "#2E5B3F",
    accentContrast: "#FFFFFF",
    selectedRowSurface: "#FFFFFF",
    focusRing: "#2E5B3F",
    codeSurface: "#F4F0E8",
    codeBorder: "rgba(25,24,23,0.14)",
    codeText: "#2B2722",
    inlineCodeSurface: "#EFEAE1",
  },
  dark: {
    appBackground: "#0B0C0D",
    raisedSurface: "#17191B",
    sidebarSurface: "#111314",
    hairlineBorder: "rgba(255,255,255,0.12)",
    textPrimary: "#ECEDEA",
    textSecondary: "#B4B6B1",
    textMuted: "#92958E",
    accent: "#86B894",
    accentContrast: "#0B0C0D",
    selectedRowSurface: "#1A1D1F",
    focusRing: "#93C7A1",
    codeSurface: "#101214",
    codeBorder: "rgba(255,255,255,0.12)",
    codeText: "#D8DAD5",
    inlineCodeSurface: "#222527",
  },
};

/** `focusRing` -> `--kelp-focus-ring`. */
export function tokenVarName(name: keyof KelpTokens): string {
  return `--kelp-${name.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)}`;
}
