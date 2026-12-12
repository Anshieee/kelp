import "./fonts.css";
import "./workspace.css";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import App from "./App";
import { ThemeShell } from "./ThemeShell";

const host = document.getElementById("root");
if (!host) throw new Error("missing #root");

createRoot(host).render(
  <StrictMode>
    <ThemeShell>
      <App />
    </ThemeShell>
  </StrictMode>,
);
