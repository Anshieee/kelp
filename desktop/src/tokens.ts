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
    appBackground: "#F7F6F0",
    raisedSurface: "#FFFDF8",
    sidebarSurface: "#173447",
    hairlineBorder: "#D5DAD6",
    textPrimary: "#1D3442",
    textSecondary: "#50636D",
    textMuted: "#61717A",
    accent: "#A64028",
    accentContrast: "#FFFFFF",
    selectedRowSurface: "#E7EEEB",
    focusRing: "#AC482D",
    codeSurface: "#193545",
    codeBorder: "#314D59",
    codeText: "#EDF4ED",
    inlineCodeSurface: "#E7ECE8",
  },
  dark: {
    appBackground: "#172A35",
    raisedSurface: "#203743",
    sidebarSurface: "#102635",
    hairlineBorder: "#3C5360",
    textPrimary: "#F2EFE4",
    textSecondary: "#BCCBD0",
    textMuted: "#A1B3BC",
    accent: "#FFA685",
    accentContrast: "#262F34",
    selectedRowSurface: "#2B4350",
    focusRing: "#FFAF92",
    codeSurface: "#0F222D",
    codeBorder: "#3B5361",
    codeText: "#E6EFE9",
    inlineCodeSurface: "#304957",
  },
};

/** `focusRing` -> `--kelp-focus-ring`. */
export function tokenVarName(name: keyof KelpTokens): string {
  return `--kelp-${name.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)}`;
}
