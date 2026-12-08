import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import { createElement } from "react";
import { act, create } from "react-test-renderer";
import ts from "typescript";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

// Render the real transcript and block guards without MUI or the browser viewer.
const blocksUrl = new URL("../src/Blocks.tsx", import.meta.url).href;
const stub = (source) => `data:text/javascript,${encodeURIComponent(source)}`;
const imports = new Map([
  ["@mui/material", stub(`
    export const Box = "div", Stack = "div", Typography = "span", Button = "button";
    export const Chip = "span", CircularProgress = "span";
  `)],
  ["./ComputerCard", stub("export default () => null;")],
  ["./chatEvents", new URL("../src/chatEvents.ts", import.meta.url).href],
]);
const hooks = registerHooks({
  resolve(specifier, context, next) {
    const url = context.parentURL === blocksUrl && imports.get(specifier);
    return url ? { shortCircuit: true, url } : next(specifier, context);
  },
  load(url, context, next) {
    if (url !== blocksUrl) return next(url, context);
    const { outputText } = ts.transpileModule(readFileSync(new URL(url), "utf8"), {
      compilerOptions: { jsx: ts.JsxEmit.ReactJSX, module: ts.ModuleKind.ESNext },
    });
    return { shortCircuit: true, format: "module", source: outputText };
  },
});
const { MessageBody } = await import(blocksUrl);
hooks.deregister();

const tool = (status) => ({
  type: "tool_call",
  call_id: "call-1",
  tool: "edit",
  label: "Edit",
  summary: "",
  status,
  duration_ms: null,
  effects: [],
  approval_id: null,
  detail: {},
  surface: null,
  session: null,
});
const approval = (status) => ({
  type: "approval",
  approval: { id: "approval-1", tool: "edit", title: "Confirm edit", status },
});

function render(t, blocks, onDecide) {
  const message = { id: "m1", role: "assistant", blocks };
  let renderer;
  t.after(() => {
    if (renderer) act(() => renderer.unmount());
  });
  act(() => { renderer = create(createElement(MessageBody, { message, onDecide })); });
  return renderer.root;
}

function captionLabels(root) {
  return root.findAllByType("span")
    .filter((node) => node.props.variant === "caption")
    .map((node) => node.children.join(""));
}

test("an inherited tool status name renders as literal transcript text", (t) => {
  const root = render(t, [tool("__proto__")]);
  assert.deepEqual(captionLabels(root), ["Edit", "__proto__"]);
});

test("an inherited approval status name renders literally without controls", (t) => {
  const root = render(t, [approval("__proto__")], () => assert.fail("unexpected decision"));
  assert.deepEqual(captionLabels(root), ["__proto__"]);
  assert.deepEqual(root.findAllByType("button"), []);
});

test("known statuses keep their labels and pending is read-only without a handler", (t) => {
  const root = render(t, [tool("waiting_approval"), approval("consumed"), approval("pending")]);
  assert.deepEqual(captionLabels(root), ["Edit", "needs approval", "Approved", "Waiting for you"]);
  assert.deepEqual(root.findAllByType("button"), []);
});

test("only pending approvals expose decision controls when a handler is supplied", (t) => {
  const decisions = [];
  const root = render(t, [approval("pending"), approval("denied")], (...args) => decisions.push(args));
  const buttons = root.findAllByType("button");
  assert.deepEqual(buttons.map((button) => button.children.join("")), ["Approve", "Deny"]);
  for (const button of buttons) act(() => { button.props.onClick(); });
  assert.deepEqual(decisions, [["approval-1", "approve"], ["approval-1", "deny"]]);
  assert.deepEqual(captionLabels(root), ["Denied"]);
});
