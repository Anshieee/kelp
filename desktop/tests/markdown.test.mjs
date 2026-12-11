// Renders the real assistant markdown component, with only MUI and the Tauri
// link command stubbed, so marker spacing is tested through the app's path.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import ts from "typescript";

process.env.NODE_ENV = "test";
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const stub = (source) => `data:text/javascript,${encodeURIComponent(source)}`;
const mui = stub(`
const React = globalThis.React;
const clean = ({ sx, ...props }) => props;
export const Box = ({ children, component: C = "div", ...props }) => React.createElement(C, clean(props), children);
export const Typography = ({ children, component: C = "p", ...props }) => React.createElement(C, clean(props), children);
export const Link = ({ children, ...props }) => React.createElement("a", clean(props), children);
`);
const muiStyles = stub(`
export const useTheme = () => ({ kelp: {
  appBackground: "#fff", raisedSurface: "#fff", sidebarSurface: "#fafafa",
  hairlineBorder: "#ccc", textPrimary: "#111", textSecondary: "#555",
  textMuted: "#777", accent: "#080", accentContrast: "#fff",
  selectedRowSurface: "#eee", focusRing: "#080", codeSurface: "#fff",
  codeBorder: "#ccc", codeText: "#111", inlineCodeSurface: "#eee",
} });
`);
const tauri = stub(`export const openExternal = async () => {};`);

registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@mui/material") return { shortCircuit: true, url: mui };
    if (specifier === "@mui/material/styles") return { shortCircuit: true, url: muiStyles };
    if (specifier === "./tauri" && (context.parentURL ?? "").endsWith("markdown.tsx")) {
      return { shortCircuit: true, url: tauri };
    }
    return next(specifier, context);
  },
  load(url, context, next) {
    if (url.endsWith("markdown.tsx")) {
      const { outputText } = ts.transpileModule(readFileSync(new URL(url), "utf8"), {
        compilerOptions: { jsx: ts.JsxEmit.ReactJSX, module: ts.ModuleKind.ESNext },
      });
      return { shortCircuit: true, format: "module", source: outputText };
    }
    return next(url, context);
  },
});

const React = await import("react");
globalThis.React = React;
const { act, create } = await import("react-test-renderer");
const { Markdown } = await import("../src/markdown.tsx");

function textOf(node) {
  if (node === null || node === undefined || node === false) return "";
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(textOf).join("");
  return textOf(node.children);
}

async function render(markdown) {
  let tree;
  await act(async () => {
    tree = create(React.createElement(Markdown, { text: markdown }));
  });
  const text = textOf(tree.toJSON());
  await act(async () => tree.unmount());
  return text;
}

test("numeric markers keep their space in headings and lists", async () => {
  const exact = await render("## 1. If you mean an LP solver/modeling package (Python, R, etc.)");
  console.log("heading DOM text:", JSON.stringify(exact));
  assert.equal(exact, "1. If you mean an LP solver/modeling package (Python, R, etc.)");
  assert.equal(
    await render("### 1.If you mean an LP solver/modeling package (Python, R, etc.)"),
    "1. If you mean an LP solver/modeling package (Python, R, etc.)",
  );
  assert.equal(await render("### 1)Text"), "1) Text");
  assert.equal(await render("### 1.**Bold**"), "1. Bold");
  assert.equal(await render("### 1.2 release notes"), "1.2 release notes");
  assert.equal(await render("1.**Bold item**"), "Bold item");
  assert.equal(await render("1)Plain item"), "Plain item");
});
