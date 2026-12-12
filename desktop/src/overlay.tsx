import "./fonts.css";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import OverlayPanel from "./OverlayPanel";
import { ThemeShell } from "./ThemeShell";

const host = document.getElementById("root");
if (!host) throw new Error("missing #root");

// No CssBaseline here on purpose: it paints `body` with the theme background,
// which would fill the transparent window. The reset lives in overlay.html.
createRoot(host).render(
  <StrictMode>
    <ThemeShell baseline={false}>
      <OverlayPanel />
    </ThemeShell>
  </StrictMode>,
);
