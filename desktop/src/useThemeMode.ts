import { useSyncExternalStore } from "react";

import { readThemeMode, writeThemeMode } from "./themeMode";
import { TOKENS, type ThemeMode } from "./tokens";

let mode = readThemeMode();
const listeners = new Set<() => void>();

function update(next: ThemeMode) {
  if (next === mode) return;
  mode = next;
  listeners.forEach((notify) => notify());
}

function toggle() {
  const next = mode === "light" ? "dark" : "light";
  writeThemeMode(next);
  update(next);
}

// Storage events reach the other webviews, never the one that made the edit.
function sync() {
  update(readThemeMode());
}

function subscribe(notify: () => void) {
  listeners.add(notify);
  if (listeners.size === 1) window.addEventListener("storage", sync);
  return () => {
    listeners.delete(notify);
    if (!listeners.size) window.removeEventListener("storage", sync);
  };
}

export function useThemeMode() {
  const current = useSyncExternalStore(subscribe, () => mode);
  return { mode: current, tokens: TOKENS[current], toggle };
}
