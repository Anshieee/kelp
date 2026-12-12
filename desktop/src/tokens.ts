/** Shared by MUI, the transparent overlay and the plain CSS setup window. */
export type ThemeMode = "light" | "dark";

export interface KelpTokens {
  appBackground: string;
  raisedSurface: string;
  sidebarSurface: string;
  hairlineBorder: string;
  controlBorder: string;
  textPrimary: string;
  textSecondary: string;
  textMuted: string;
  accent: string;
  accentContrast: string;
  selectedRowSurface: string;
  userSurface: string;
  focusRing: string;
  codeSurface: string;
  codeBorder: string;
  codeText: string;
  inlineCodeSurface: string;
  live: string;
  shadow: string;
}

export const TOKENS: Record<ThemeMode, KelpTokens> = {
  light: {
    appBackground: "#FFFFFF",
    raisedSurface: "#FFFFFF",
    sidebarSurface: "#EFF6F5",
    hairlineBorder: "#DFE8E7",
    controlBorder: "#CBDAD8",
    textPrimary: "#192C30",
    textSecondary: "#475F64",
    textMuted: "#607477",
    accent: "#08796D",
    accentContrast: "#FFFFFF",
    selectedRowSurface: "#CDEBE4",
    userSurface: "#DFF4EE",
    focusRing: "#159789",
    codeSurface: "#F5F8F9",
    codeBorder: "#DBE5E7",
    codeText: "#213D48",
    inlineCodeSurface: "#EBF1F3",
    live: "#16A172",
    shadow: "0 4px 18px rgba(18, 57, 56, .07), 0 1px 3px rgba(18, 57, 56, .05)",
  },
  dark: {
    appBackground: "#111B20",
    raisedSurface: "#1B292F",
    sidebarSurface: "#0D171B",
    hairlineBorder: "#28393E",
    controlBorder: "#384E54",
    textPrimary: "#EDF5F5",
    textSecondary: "#B4C8CA",
    textMuted: "#95ACB0",
    accent: "#65DDC6",
    accentContrast: "#062E2B",
    selectedRowSurface: "#193F3D",
    userSurface: "#1B433F",
    focusRing: "#53C9B4",
    codeSurface: "#0C151A",
    codeBorder: "#2B3D44",
    codeText: "#D6E8ED",
    inlineCodeSurface: "#1A292F",
    live: "#4ADBA1",
    shadow: "0 6px 22px rgba(0, 6, 10, .26), 0 1px 4px rgba(0, 6, 10, .16)",
  },
};

/** `focusRing` -> `--kelp-focus-ring`. */
export function tokenVarName(name: keyof KelpTokens): string {
  return `--kelp-${name.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)}`;
}
