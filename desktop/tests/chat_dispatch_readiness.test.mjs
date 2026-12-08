import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import ts from "typescript";

process.env.NODE_ENV = "test";
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const windowHandlers = new Map();
globalThis.window = {
  __TAURI_INTERNALS__: {},
  addEventListener(name, handler) { windowHandlers.set(name, handler); },
  removeEventListener(name, handler) {
    if (windowHandlers.get(name) === handler) windowHandlers.delete(name);
  },
};

// Real hook, bridge, reducer and component handlers. Only the platform IPC
// and presentation dependencies are substituted; no DOM/window is launched.
const stub = (source) => `data:text/javascript,${encodeURIComponent(source)}`;
const core = stub("export const invoke = (...args) => globalThis.dispatchIpc(...args);");
const event = stub("export const listen = (...args) => globalThis.dispatchListen(...args);");
const windowApi = stub(`export const getCurrentWindow = () => ({
  onFocusChanged(handler) { globalThis.dispatchFocus = handler; return () => {}; },
});`);
const mui = stub(
  "const passthrough = ({children}) => children;\n" +
  ["Box", "Avatar", "Chip", "CircularProgress", "Dialog", "DialogActions", "DialogContent",
    "DialogContentText", "DialogTitle", "Divider", "Drawer", "List", "ListItemText",
    "ListSubheader", "Paper", "Stack", "Tab", "Tabs", "TextField", "Tooltip", "Typography",
  ].map((name) => `export const ${name} = passthrough;`).join("\n") +
  "\nexport const Alert = ({children,action}) => action ?? children;" +
  "\nexport const InputBase = () => null;" +
  "\nexport const IconButton = () => null;" +
  "\nexport const ListItemButton = ({children}) => children;" +
  "\nexport const Button = ({children}) => children;",
);
const icon = stub("export default () => null;");
const blocks = stub("export const MessageBody = () => null, MessagePlaceholder = () => null;");
const viewer = stub("export const useViewer = () => ({});");
const src = new URL("../src/", import.meta.url).href;
registerHooks({
  resolve(specifier, context, next) {
    const ui = /\/(?:App|OverlayPanel)\.tsx$/.test(context.parentURL ?? "");
    const url =
      ({
        "@tauri-apps/api/core": core,
        "@tauri-apps/api/event": event,
        "@tauri-apps/api/window": windowApi,
        "@mui/material": mui,
      })[specifier] ??
      (specifier.startsWith("@mui/icons-material/") ? icon : null) ??
      (ui ? { "./Blocks": blocks, "./ComputerPane": icon, "./useViewer": viewer }[specifier] : null);
    if (url) return { shortCircuit: true, url };
    if (context.parentURL?.startsWith(src) && /^\.\.?\/[^.]+$/.test(specifier)) {
      return { shortCircuit: true, url: new URL(`${specifier}.ts`, context.parentURL).href };
    }
    return next(specifier, context);
  },
  load(url, context, next) {
    if (url.startsWith(src) && url.endsWith(".tsx")) {
      const { outputText } = ts.transpileModule(readFileSync(new URL(url), "utf8"), {
        compilerOptions: { jsx: ts.JsxEmit.ReactJSX, module: ts.ModuleKind.ESNext },
      });
      return { shortCircuit: true, format: "module", source: `import.meta.env = {DEV:false};\n${outputText}` };
    }
    return next(url, context);
  },
});

const React = await import("react");
const { act, create } = await import("react-test-renderer");
const { useChat, useChatDraft } = await import("../src/useChat.ts");
const { default: App } = await import("../src/App.tsx");
const { default: OverlayPanel } = await import("../src/OverlayPanel.tsx");
const { Alert, Button, Dialog, IconButton, InputBase, ListItemButton } = await import("@mui/material");
const { MessageBody } = await import(blocks);

function deferred() {
  return Promise.withResolvers();
}
const thread = (id) => ({ id, title: id, updated_at: "2026-01-01T00:00:00Z" });
const snapshot = (id, last_seq = 0, messages = []) => ({
  thread: thread(id), last_seq, messages, has_more: false,
});
const ANSWER = "Exact streamed answer";
const assistant = { id: "m1", role: "assistant", blocks: [{ type: "text", text: ANSWER }] };
const outage = { status: 0, code: "transport", message: "fixture outage", retryable: true };

function transport(options = {}) {
  const calls = [];
  const callbacks = [];
  const unlistens = [];
  const frames = new Map();
  const feeds = new Map();
  const enabled = new Set();
  let bodyHeld = false;
  let generation = options.generation ?? "1";
  const effects = [];
  let created = false;
  const emitRaw = (name, payload) => {
    for (const listener of callbacks) {
      if (listener.live && listener.name === name) listener.callback({ payload });
    }
  };
  const emit = (name, payload) => emitRaw(name, options.mode === "hosted" && name.startsWith("chat-")
    ? { sessionGeneration: generation, ...payload } : payload);
  const replay = (id) => {
    if (bodyHeld || !enabled.has(id) || !feeds.has(id)) return;
    for (const payload of frames.get(id) ?? []) {
      if (Number(payload.id) <= feeds.get(id)) continue;
      emit("chat-event", payload);
      feeds.set(id, Number(payload.id));
    }
  };
  const append = (id, type, data) => {
    const log = frames.get(id) ?? [];
    log.push({ threadId: id, id: String(log.length + 1), event: type, data,
      ...(options.mode === "hosted" ? { sessionGeneration: generation } : {}) });
    frames.set(id, log);
    replay(id);
  };
  const header = (id) => {
    enabled.add(id);
    emit("chat-stream-state", { threadId: id, state: "open",
      ...(options.mode === "hosted" ? { sessionGeneration: generation } : {}) });
    replay(id);
  };
  globalThis.dispatchListen = async (name, callback) => {
    const listener = { name, callback, live: false };
    callbacks.push(listener);
    await options.listen?.(name, callbacks.length);
    listener.live = true;
    return () => {
      assert.equal(listener.live, true, "each registration is removed at most once");
      listener.live = false;
      unlistens.push(name);
      return options.unlisten?.(name);
    };
  };
  globalThis.dispatchIpc = async (command, args) => {
    const route = command === "bridge_api" ? `${args.method} ${args.path.split("?")[0]}` : command;
    calls.push({ route, args });
    if (route === "bridge_backend") return options.backend ? options.backend() : options.mode ?? "local";
    if (route === "bridge_hosted_session_generation") {
      assert.equal(options.mode, "hosted");
      return options.metadata ? options.metadata(generation) : { generation };
    }
    if (options.mode === "hosted" && /^bridge_(?:api|open_stream|close_stream)$/.test(command)) {
      if (typeof args.expectedGeneration !== "string" || !/^(0|[1-9][0-9]{0,19})$/.test(args.expectedGeneration) ||
          BigInt(args.expectedGeneration) > 18446744073709551615n) {
        throw { status: 400, code: "hosted_generation_required", message: "A hosted session generation is required.", retryable: false };
      }
      if (args.expectedGeneration !== generation) {
        throw { status: 409, code: "hosted_session_changed", message: "The hosted session changed.", retryable: false };
      }
      effects.push({ generation, route });
    }
    if (route === "GET /api/threads") {
      if (options.list) return options.list();
      return { threads: (created ? ["NEW"] : options.ids ?? ["A", "B"]).map(thread) };
    }
    if (route === "POST /api/threads") {
      if (typeof options.create === "function") await options.create();
      else await options.create?.promise;
      created = true;
      return { thread: thread("NEW") };
    }
    if (route.startsWith("GET /api/threads/")) {
      const id = route.split("/").at(-1);
      return options.snapshot ? options.snapshot(id, calls) : snapshot(id);
    }
    if (route.endsWith("/turns")) {
      const id = route.split("/").at(-2);
      if (options.turn) return options.turn(id, args.body);
      append(id, "turn_started", { turn_id: "turn-1" });
      append(id, "message_created", { message: { ...assistant, blocks: [] } });
      append(id, "token_delta", { message_id: "m1", text: ANSWER });
      return { turn_id: "turn-1" };
    }
    if (route === "bridge_open_stream") {
      feeds.set(args.threadId, args.after);
      if (!options.holdHeaders) header(args.threadId);
      return options.open?.(args, calls);
    }
    if (route === "bridge_close_stream") {
      await options.close?.(args);
      feeds.delete(args.threadId);
      enabled.delete(args.threadId);
      return;
    }
    if (route === "bridge_sign_out") {
      generation = String(BigInt(generation) + 1n);
      feeds.clear();
      enabled.clear();
      return { ok: true, revoked: 0, revocation: "unconfirmed" };
    }
    if (route === "bridge_sign_in") {
      if (options.signInWire) return options.signInWire(generation);
      const result = options.signIn ? await options.signIn() : { ok: true };
      if (result?.ok !== true) return result;
      generation = String(BigInt(generation) + 1n);
      feeds.clear();
      enabled.clear();
      return { ok: true, generation };
    }
    if (/^POST \/api\/approvals\/[^/]+\/decision$/.test(route)) return {};
    if (/^POST \/api\/turns\/[^/]+\/(?:stop|retry)$/.test(route) || route === "resize_overlay") return {};
    throw new Error(`Unexpected IPC: ${route}`);
  };
  return {
    calls, callbacks, unlistens, frames, feeds, emit, emitRaw, append, header, effects,
    advance: () => {
      generation = String(BigInt(generation) + 1n);
      feeds.clear();
      enabled.clear();
      return generation;
    },
    holdBody: () => { bodyHeld = true; },
    releaseBody: (id) => { bodyHeld = false; replay(id); },
    notice: (value = generation) => emit("bridge-hosted-session-changed", { generation: value }),
    count: (route) => calls.filter((call) => call.route === route).length,
    posts: () => calls.filter(({ route }) => /^POST \/api\/threads\/[^/]+\/turns$/.test(route)),
  };
}

async function mount(t, Component, strict = false) {
  const ref = {};
  function Probe() {
    ref.chat = useChat();
    return null;
  }
  await act(async () => {
    const element = React.createElement(Component ?? Probe);
    ref.view = create(strict ? React.createElement(React.StrictMode, null, element) : element);
  });
  let mounted = true;
  ref.unmount = async () => {
    if (!mounted) return;
    mounted = false;
    await act(async () => ref.view.unmount());
  };
  t.after(ref.unmount);
  return ref;
}

async function run(fn) {
  let result;
  await act(async () => { result = await fn(); });
  return result;
}
async function start(fn) {
  let pending;
  await act(async () => { pending = fn(); });
  return { pending };
}
const input = (ui) => ui.view.root.findByType(InputBase);
const renderedAnswer = (ui) =>
  ui.view.root.findByType(MessageBody).props.message.blocks.map((block) => block.text).join("");
const iconButton = (ui, name) => ui.view.root.findAllByType(IconButton).find((node) => node.props["aria-label"] === name);
const button = (ui, label) => ui.view.root.findAllByType(Button).find((node) => node.props.children === label);
const click = (node) => run(() => node.props.onClick());
const enter = (node) => run(() => node.props.onKeyDown({ key: "Enter", preventDefault() {} }));
const type = (ui, value) => run(() => input(ui).props.onChange({ target: { value } }));
const select = (ui, id) => click(ui.view.root.findAllByType(ListItemButton).find((node) => node.props.children.props.primary === id));
// Exercise the frozen implementation at its original public call shape so
// the baseline fails for the race, not for a missing second parameter.
const send = (chat, target, text) =>
  "sendTarget" in chat ? chat.send(target, text) : chat.send(text);

test("Hosted wire: two renderers cannot apply old chat intents to a replacement before the hint", async (t) => {
  const io = transport({ mode: "hosted" });
  const running = await mount(t);
  const terminal = await mount(t);
  await run(() => running.chat.openThread("A"));
  await run(() => terminal.chat.openThread("B"));
  await run(() => {
    io.append("A", "turn_started", { turn_id: "running" });
    io.append("B", "turn_started", { turn_id: "terminal" });
    io.append("B", "turn_finished", { message_status: "failed" });
  });
  assert.equal(running.chat.turnId, "running");
  assert.equal(terminal.chat.turnId, "terminal");
  const oldRunning = running.chat;
  const oldTerminal = terminal.chat;
  assert.equal(await run(() => terminal.chat.signIn("opaque", "device")), true);
  const boundary = io.calls.length;
  await run(() => oldRunning.stop());
  // The native rejection can promptly invalidate the losing renderer, so
  // exercise the rest as retained intents rather than forcing new dispatches.
  await run(() => oldTerminal.retry());
  await run(() => oldTerminal.decide("approval", "approve"));
  await run(() => oldTerminal.newChat());
  await run(() => oldTerminal.openThread("A"));
  const readBoundary = io.calls.length;
  await run(() => oldTerminal.recover());
  await run(() => oldTerminal.refreshThreads());
  assert.equal(io.calls.length, readBoundary, "retained recovery/list callbacks cannot switch to an ambient session");
  assert.equal(await run(() => oldTerminal.send(oldTerminal.sendTarget, "old draft")), "blocked");
  assert.deepEqual(io.calls.slice(boundary).filter(({ route }) => route.startsWith("POST")).map(
    ({ route, args }) => [route, args.expectedGeneration]), [["POST /api/turns/running/stop", "1"]]);
  assert.deepEqual(io.effects.filter(({ generation, route }) => generation === "2" && route.startsWith("POST")), []);
  await run(() => io.notice());
  assert.equal(running.chat.activeId, null);
});

test("Hosted wire: a stale snapshot and queued close cannot open or close the replacement registry", async (t) => {
  const gate = deferred();
  const open = deferred();
  let opens = 0;
  const io = transport({
    mode: "hosted",
    snapshot: (id) => id === "B" ? gate.promise : snapshot(id),
    open: () => ++opens === 1 ? open.promise : undefined,
  });
  const old = await mount(t);
  const replacement = await mount(t);
  const original = await start(() => old.chat.openThread("A"));
  const { pending } = await start(() => old.chat.openThread("B"));
  assert.equal(io.count("GET /api/threads/B"), 1);
  await run(() => replacement.chat.signIn("new"));
  await run(() => replacement.chat.openThread("A"));
  await run(() => open.resolve());
  assert.equal(await original.pending, null);
  await run(() => gate.resolve(snapshot("B")));
  assert.equal(await pending, null);
  assert.deepEqual(io.effects.filter(({ generation, route }) => generation === "2" &&
    /^bridge_(?:open|close)_stream$/.test(route)), [{ generation: "2", route: "bridge_open_stream" }]);
  assert.deepEqual(io.calls.filter(({ route }) => /^bridge_(?:open|close)_stream$/.test(route)).map(
    ({ route, args }) => [route, args.threadId, args.expectedGeneration]), [
    ["bridge_open_stream", "A", "1"], ["bridge_open_stream", "A", "2"],
    ["bridge_close_stream", "A", "1"], ["bridge_open_stream", "B", "1"],
  ]);
  assert.ok(io.feeds.has("A"), "the replacement's same-thread registration is still live");
});

for (const [action, route, invoke] of [
  ["Send", "POST /api/threads/A/turns", (chat) => chat.send(chat.sendTarget, "old draft")],
  ["Stop", "POST /api/turns/old-turn/stop", (chat) => chat.stop()],
  ["retry", "POST /api/turns/old-turn/retry", (chat) => chat.retry()],
  ["approval", "POST /api/approvals/old-approval/decision", (chat) => chat.decide("old-approval", "deny")],
  ["New chat", "POST /api/threads", (chat) => chat.newChat()],
]) {
  test(`Hosted wire: ${action} carries its old generation when a second renderer commits without a hint`, async (t) => {
    const io = transport({ mode: "hosted" });
    const old = await mount(t);
    const replacement = await mount(t);
    await run(() => old.chat.openThread("A"));
    await run(() => {
      if (action === "Stop" || action === "retry") io.append("A", "turn_started", { turn_id: "old-turn" });
      if (action === "retry") io.append("A", "turn_finished", { message_status: "error" });
    });
    const retained = old.chat;
    assert.ok(retained.sendTarget);
    assert.equal(await run(() => replacement.chat.signIn("opaque")), true);
    await run(() => invoke(retained));
    assert.deepEqual(io.calls.filter((entry) => entry.route === route).map(({ args }) => args.expectedGeneration), ["1"]);
    assert.equal(io.effects.filter((entry) => entry.route === route).length, 0);
    assert.equal(old.chat.activeId, null);
    await run(() => invoke(retained));
    assert.equal(io.count(route), 1, "retained intent cannot try again under the new generation");
  });
}

test("Hosted wire: retained row and New chat handlers cannot borrow a replacement render; draft needs a new action", async (t) => {
  const approval = { id: "old-approval", tool: "fixture", title: "Allow fixture", status: "pending" };
  const io = transport({
    mode: "hosted",
    list: () => ({ threads: [thread("A"), { ...thread("B"), title: "New chat" }] }),
    snapshot: (id) => snapshot(id, 0, id === "A" ?
      [{ ...assistant, blocks: [{ type: "approval", approval }] }] : []),
  });
  const ui = await mount(t, App);
  const replacement = await mount(t);
  await select(ui, "A");
  await type(ui, "keep this draft");
  const newRow = () => ui.view.root.findAllByType(ListItemButton).find((node) => node.props["aria-label"] === "Open New chat");
  const row = newRow().props.onClick;
  const create = ui.view.root.findAllByType(Button).find((node) => node.props["aria-label"] === "New chat").props.onClick;
  const oldApproval = ui.view.root.findByType(MessageBody).props.onDecide;
  assert.equal(typeof oldApproval, "function");
  const oldSend = iconButton(ui, "Send").props.onClick;
  assert.equal(await run(() => replacement.chat.signIn("opaque")), true);
  await run(() => io.notice());
  const boundary = io.calls.length;
  await run(row);
  await run(create);
  await run(oldSend);
  await run(() => oldApproval("old-approval", "approve"));
  assert.equal(io.calls.length, boundary);
  assert.equal(input(ui).props.value, "keep this draft");
  assert.equal(input(ui).props.placeholder, "Start a new chat first");
  await click(newRow());
  assert.equal(input(ui).props.placeholder, "Ask Kelp…");
  await click(iconButton(ui, "Send"));
  assert.equal(io.posts().at(-1).args.expectedGeneration, "2");
  assert.equal(io.posts().at(-1).args.body.text, "keep this draft");
});

test("Hosted wire: hint before earlier IPC replies clears the old transcript and prevents a late snapshot open", async (t) => {
  const staleList = deferred();
  const staleSnapshot = deferred();
  let reads = 0;
  const io = transport({
    mode: "hosted",
    list: () => {
      reads++;
      return reads === 3 ? staleList.promise : { threads: [thread("A"), thread("B")] };
    },
    snapshot: (id) => id === "B" ? staleSnapshot.promise : snapshot(id, 0, [assistant]),
  });
  const old = await mount(t);
  const other = await mount(t);
  await run(() => old.chat.openThread("A"));
  assert.deepEqual(old.chat.messages, [assistant]);
  const list = await start(() => old.chat.refreshThreads());
  const opening = await start(() => old.chat.openThread("B"));
  await run(() => other.chat.signIn("other"));
  await run(() => io.notice());
  await run(() => {
    staleList.resolve({ threads: [thread("obsolete")] });
    staleSnapshot.resolve(snapshot("B", 42, [assistant]));
  });
  assert.equal(await list.pending, false);
  assert.equal(await opening.pending, null);
  assert.equal(old.chat.activeId, null);
  assert.deepEqual(old.chat.messages, []);
  assert.deepEqual(old.chat.threads.map(({ id }) => id), ["A", "B"]);
  assert.equal(io.calls.filter(({ route, args }) => route === "bridge_open_stream" && args.threadId === "B").length, 0);
});

test("Hosted wire: a hint without a locked generation change never grants its claimed generation", async (t) => {
  const io = transport({ mode: "hosted" });
  const probe = await mount(t);
  await run(() => probe.chat.openThread("A"));
  const retained = probe.chat;
  await run(() => io.notice("2"));
  assert.equal(probe.chat.activeId, null);
  await run(() => retained.send(retained.sendTarget, "old draft"));
  assert.equal(io.posts().length, 0);
  await run(() => probe.chat.openThread("B"));
  assert.equal(io.feeds.has("A"), false, "a still-live registration is closed with its original stamp");
  assert.equal(io.calls.findLast(({ route }) => route === "bridge_open_stream").args.expectedGeneration, "1");
});

test("Hosted wire: explicit logout is not revived by a notice, focus, or malformed sign-in receipt", async (t) => {
  let io;
  io = transport({ mode: "hosted", signInWire: () => ({ ok: true, generation: Number(io.advance()) }) });
  const probe = await mount(t);
  await run(() => probe.chat.signOut());
  io.advance();
  const boundary = io.calls.length;
  await run(() => io.notice());
  await run(() => probe.chat.recoverOnFocus({ resumeHosted: true }));
  assert.equal(io.calls.length, boundary);
  assert.equal(await run(() => probe.chat.signIn("malformed")), false);
  assert.equal(probe.chat.signOutNotice, "revocation_unconfirmed");
  assert.equal(probe.chat.actionsBlocked, true);
  assert.deepEqual(probe.chat.threads, []);
  await run(() => io.notice());
  await run(() => probe.chat.recoverOnFocus({ resumeHosted: true }));
  assert.deepEqual(io.calls.slice(boundary).map(({ route }) => route),
    ["bridge_sign_in", "bridge_hosted_session_generation"]);
});

test("Hosted wire: unverified metadata cannot authorize reads, and a read mismatch is not a server 401", async (t) => {
  let value = { generation: "01" };
  const io = transport({ mode: "hosted", metadata: (generation) => value ?? { generation } });
  const old = await mount(t);
  assert.equal(old.chat.phase, "error");
  assert.equal(old.chat.failure.code, "invalid_hosted_generation");
  for (const malformed of [{}, { generation: "18446744073709551616" }, { generation: 1 }, { generation: "1\n" }]) {
    value = malformed;
    await run(() => old.chat.startSession());
    assert.equal(old.chat.phase, "error");
  }
  assert.equal(io.count("GET /api/threads"), 0);
  value = { generation: "1" };
  io.advance();
  await run(() => old.chat.startSession());
  assert.equal(io.count("GET /api/threads"), 1);
  assert.notEqual(old.chat.phase, "signed-out");
  value = null;
  await run(() => old.chat.startSession());
  assert.equal(old.chat.phase, "ready");
  assert.equal(io.calls.filter(({ route }) => route === "GET /api/threads").at(-1).args.expectedGeneration, "2");
});

test("Hosted wire: a late older auth receipt and stale notification cannot replace verified authority", async (t) => {
  const receipt = deferred();
  let io;
  let attempts = 0;
  io = transport({ mode: "hosted", signInWire: () =>
    ++attempts === 1 ? receipt.promise : { ok: true, generation: io.advance() } });
  const old = await mount(t);
  const newer = await mount(t);
  await run(() => old.chat.openThread("A"));
  const attempt = await start(() => old.chat.signIn("earlier"));
  io.advance(); // Earlier candidate committed, but its receipt has not arrived.
  assert.equal(await run(() => newer.chat.signIn("later")), true);
  await run(() => receipt.resolve({ ok: true, generation: "2" }));
  assert.equal(await attempt.pending, false);
  assert.equal(old.chat.activeId, null);
  await run(() => old.chat.openThread("B"));
  const boundary = io.calls.length;
  await run(() => io.notice("2"));
  assert.equal(old.chat.activeId, "B");
  assert.equal(io.calls.length, boundary);
  assert.equal(io.calls.findLast(({ route }) => route === "bridge_open_stream").args.expectedGeneration, "3");
});

test("Hosted wire: unstamped, stale, and wrong-thread frames cannot project into an armed chat", async (t) => {
  const io = transport({ mode: "hosted" });
  const probe = await mount(t);
  await run(() => probe.chat.openThread("A"));
  const target = probe.chat.sendTarget;
  assert.ok(target);
  await run(() => {
    for (const props of [{}, { sessionGeneration: "0" }, { threadId: "B", sessionGeneration: "1" }]) {
      io.emitRaw("chat-event", { threadId: "A", id: "1", event: "turn_started", data: { turn_id: "wrong" }, ...props });
      io.emitRaw("chat-stream-state", { threadId: "A", state: "closed", ...props });
    }
  });
  assert.equal(probe.chat.turnId, null);
  assert.equal(probe.chat.sendTarget, target);
});

test("main: a parked draft cannot dispatch before its selected snapshot installs", async (t) => {
  const gate = deferred();
  const io = transport({ snapshot: async (id) => {
    await gate.promise;
    // This is the failing ordering: the GET can include the text & watermark
    // of a send that was allowed ahead of it, but not the active turn state.
    const n = io.frames.get(id)?.length ?? 0;
    return snapshot(id, n, n ? [assistant] : []);
  } });
  const ui = await mount(t, App);
  await select(ui, "A");
  assert.equal(input(ui).props.disabled, false, "the parked composer remains editable");
  await type(ui, "parked draft");
  const enabledWhileParked = !iconButton(ui, "Send").props.disabled;
  await enter(input(ui));
  const pendingPostCount = io.posts().length;
  await run(() => gate.resolve());
  if (!pendingPostCount) await enter(input(ui));
  assert.equal(renderedAnswer(ui), ANSWER);
  assert.equal(pendingPostCount, 0, `snapshot still pending; eventual Stop=${!!iconButton(ui, "Stop")}`);
  assert.equal(enabledWhileParked, false);
  assert.equal(io.posts().length, 1);
  assert.ok(iconButton(ui, "Stop"), "exact text does not substitute for turn lifecycle");
});

test("both JS registrations precede native open and POST", async (t) => {
  const eventGate = deferred();
  const stateGate = deferred();
  const io = transport({ holdHeaders: true, listen: (name) =>
    name === "chat-event" ? eventGate.promise : stateGate.promise });
  const ref = await mount(t);
  const { pending } = await start(() => ref.chat.openThread("A"));
  const whileNeither = io.count("bridge_open_stream");
  await run(() => send(ref.chat, ref.chat.sendTarget, "before event registration"));
  await run(() => eventGate.resolve());
  const whileOnlyChat = io.count("bridge_open_stream");
  await run(() => stateGate.resolve());
  const target = await run(() => pending);
  const blockedPosts = io.posts().length;
  assert.equal(whileNeither, 0, "native registration ran before JS chat-event registration");
  assert.equal(whileOnlyChat, 0, "chat-stream-state registration is required too");
  assert.equal(blockedPosts, 0);
  assert.ok(target);
});

test("control: a ready-order POST replays the lifecycle and exact text after held HTTP headers", async (t) => {
  const io = transport({ holdHeaders: true });
  const ref = await mount(t);
  const target = await run(() => ref.chat.openThread("A"));
  assert.equal(io.callbacks.filter(({ live }) => live).length, 2);
  assert.equal(io.count("bridge_open_stream"), 1);
  assert.notEqual(ref.chat.streamState, "open");
  await run(() => send(ref.chat, target, "replay after headers"));
  assert.equal(io.posts().length, 1);
  assert.equal(ref.chat.busy, false, "the POST reply did not invent a turn_started");
  await run(() => io.header("A"));
  assert.equal(ref.chat.busy, true);
  assert.equal(ref.chat.turnId, "turn-1");
  assert.equal(ref.chat.lastMessageText(ref.chat.messages[0]), ANSWER);
});

test("known loss of a lifecycle frame with exact answer text is prevented while chat-event registration is held", async (t) => {
  const listenGate = deferred();
  const io = transport({ listen: (name) => name === "chat-event" ? listenGate.promise : undefined });
  const ui = await mount(t, App);
  await select(ui, "A");
  await type(ui, "answer and lifecycle");
  // On the frozen path this starts and emits, before the callback exists.
  // A later text frame can still succeed, leaving exact text but no Stop.
  await enter(input(ui));
  const postedTooSoon = io.posts().length;
  await run(() => listenGate.resolve());
  if (postedTooSoon) {
    await run(() => io.append("A", "message_created", { message: assistant }));
  } else {
    await enter(input(ui));
  }
  assert.equal(renderedAnswer(ui), ANSWER);
  assert.equal(postedTooSoon, 0, `POST raced listen; eventual Stop=${!!iconButton(ui, "Stop")}`);
  assert.ok(iconButton(ui, "Stop"));
});

test("matching replay frames can arrive before native open IPC acknowledges registration", async (t) => {
  const gate = deferred();
  const io = transport({ open: () => gate.promise });
  const ref = await mount(t);
  const { pending } = await start(() => ref.chat.openThread("A"));
  await run(() => {
    io.append("A", "turn_started", { turn_id: "early" });
    io.append("A", "message_created", { message: assistant });
  });
  assert.equal(ref.chat.turnId, "early");
  assert.equal(ref.chat.busy, true);
  assert.equal(ref.chat.lastMessageText(ref.chat.messages[0]), ANSWER);
  assert.equal(ref.chat.sendTarget ?? null, null);
  await run(() => gate.resolve());
  assert.ok(await run(() => pending), "the successful current registration returns its exact target");
});

test("A→B→A rejects stale work and waits out an older cross-ID close", async (t) => {
  const closeA = deferred();
  const io = transport({ close: ({ threadId }) => threadId === "A" ? closeA.promise : undefined });
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  const stale = ref.chat;
  await start(() => ref.chat.openThread("B"));
  const final = await start(() => ref.chat.openThread("A"));
  const openedTooSoon = io.calls.filter(({ route, args }) =>
    route === "bridge_open_stream" && args.threadId === "A").length;
  await run(() => closeA.resolve());
  const target = await run(() => final.pending);
  const result = await run(() => send(stale, stale.sendTarget, "stale A"));
  assert.equal(openedTooSoon, 1, "the new A registration must follow any older A close");
  assert.equal(io.feeds.has("A"), true, "the older A close cannot cancel the final A");
  assert.equal(io.posts().length, 0, "old A's target cannot post into new A");
  assert.equal(result, "blocked");
  assert.equal(await run(() => send(ref.chat, target, "current A")), "accepted");
});

test("a stale snapshot cannot mutate the new selection or register its thread", async (t) => {
  const oldSnapshot = deferred();
  const io = transport({
    snapshot: (id) => id === "A" ? oldSnapshot.promise : snapshot(id, 5),
  });
  const ref = await mount(t);
  const a = await start(() => ref.chat.openThread("A"));
  const b = await start(() => ref.chat.openThread("B"));
  await run(() => oldSnapshot.resolve(snapshot("A", 10, [assistant])));
  await run(() => Promise.all([a.pending, b.pending]));
  assert.equal(ref.chat.activeId, "B");
  assert.deepEqual(ref.chat.messages, []);
  assert.deepEqual(io.calls.filter(({ route }) => route === "bridge_open_stream").map(({ args }) => args),
    [{ threadId: "B", after: 5 }]);
});

test("a stale native rejection cannot surface over a new selection", async (t) => {
  const oldOpen = deferred();
  const io = transport({ open: ({ threadId }) => threadId === "A" ? oldOpen.promise : undefined });
  const ref = await mount(t);
  const a = await start(() => ref.chat.openThread("A"));
  assert.equal(io.count("bridge_open_stream"), 1);
  const b = await start(() => ref.chat.openThread("B"));
  await run(() => io.emit("chat-stream-state", { threadId: "B", state: "open" }));
  await run(() => oldOpen.reject(outage));
  await run(() => a.pending);
  await run(() => b.pending);
  assert.equal(ref.chat.activeId, "B");
  assert.equal(ref.chat.failure, null);
});

test("a terminal stream state before open acknowledgement never authorizes a POST", async (t) => {
  const gate = deferred();
  const io = transport({ open: () => gate.promise });
  const ref = await mount(t);
  const a = await start(() => ref.chat.openThread("A"));
  await run(() => io.emit("chat-stream-state", { threadId: "A", state: "closed" }));
  await run(() => gate.resolve());
  const target = await run(() => a.pending);
  await run(() => send(ref.chat, target, "must not post"));
  assert.equal(io.posts().length, 0);
  assert.equal(target, null);
});

test("one explicit Retry can reopen a terminal stream whose original IPC is still settling", async (t) => {
  const gate = deferred();
  let opens = 0;
  const io = transport({ open: () => ++opens === 1 ? gate.promise : undefined });
  const ui = await mount(t, App);
  await select(ui, "A");
  await type(ui, "keep this draft");
  await run(() => io.emit("chat-stream-state", { threadId: "A", state: "closed" }));
  const retry = ui.view.root.findAllByType(Button).find((node) => node.props.children === "Retry");
  if (retry) await click(retry);
  assert.equal(opens, 1, "native transitions are ordered");
  await run(() => gate.resolve());
  assert.equal(opens, 2, "one explicit Retry was enough");
  assert.equal(iconButton(ui, "Send").props.disabled, false);
  assert.equal(io.posts().length, 0);
});

test("wrong-thread and invalid-cursor snapshots cannot authorize native registration", async (t) => {
  let get = 0;
  const io = transport({ snapshot: () =>
    [snapshot("B"), snapshot("A", -1), snapshot("A", 7)][get++] });
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  await run(() => ref.chat.openThread("A"));
  const invalid = io.count("bridge_open_stream");
  await run(() => ref.chat.openThread("A"));
  assert.equal(invalid, 0);
  assert.equal(io.calls.find(({ route }) => route === "bridge_open_stream")?.args.after, 7);
});

test("partial listener failure removes the successful listener and explicit recovery can retry", async (t) => {
  const io = transport({ listen: (name, n) => {
    if (name === "chat-stream-state" && n === 2) throw outage;
  } });
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  assert.equal(io.count("bridge_open_stream"), 0);
  assert.deepEqual(io.unlistens, ["chat-event"]);
  await run(() => ref.chat.openThread("A"));
  assert.equal(io.count("bridge_open_stream"), 1);
  assert.equal(io.callbacks.filter(({ live }) => live).length, 2);
  await ref.unmount();
  assert.equal(io.callbacks.filter(({ live }) => live).length, 0);
});

test("StrictMode/unmount disposes listener settlements that arrive after cleanup", async (t) => {
  const gate = deferred();
  const io = transport({ listen: () => gate.promise });
  const ref = await mount(t, undefined, true);
  await ref.unmount();
  await run(() => gate.resolve());
  assert.ok(io.callbacks.length > 0, "registrations were actually pending at teardown");
  assert.equal(io.callbacks.filter(({ live }) => live).length, 0);
});

test("a failed listener attempt disposes the other listener even if it settles late", async (t) => {
  const gate = deferred();
  const io = transport({ listen: (name) => {
    if (name === "chat-event") return gate.promise;
    throw outage;
  } });
  const ref = await mount(t);
  const opening = await start(() => ref.chat.openThread("A"));
  await run(() => gate.resolve());
  await run(() => opening.pending);
  assert.equal(io.count("bridge_open_stream"), 0);
  assert.deepEqual(io.unlistens, ["chat-event"]);
});

test("rejected native unlisten does not interrupt other cleanup or become an unhandled rejection", async (t) => {
  const io = transport({ unlisten: () => Promise.reject(outage) });
  const ref = await mount(t);
  assert.equal(io.callbacks.filter(({ live }) => live).length, 2);
  await ref.unmount();
  assert.equal(io.unlistens.length, 2);
});

test("wrong-ID states are ignored; stream failure preserves Stop and reconnects at the resume cursor", async (t) => {
  const io = transport();
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  await run(() => send(ref.chat, ref.chat.sendTarget, "start"));
  await run(() => io.emit("chat-stream-state", { threadId: "B", state: "error", message: "wrong" }));
  const afterOther = ref.chat.streamState;
  await run(() => io.emit("chat-stream-state", { threadId: "A", state: "error" }));
  assert.equal(ref.chat.busy, true);
  assert.equal(ref.chat.turnId, "turn-1");
  await run(() => ref.chat.stop());
  await run(() => ref.chat.openThread("A"));
  const opens = io.calls.filter(({ route }) => route === "bridge_open_stream").map(({ args }) => args.after);
  assert.equal(afterOther, "open");
  assert.equal(io.count("POST /api/turns/turn-1/stop"), 1);
  assert.equal(io.count("bridge_close_stream"), 0, "same-ID reconnect must not race a close");
  assert.deepEqual(opens, [0, 3]);
  assert.equal(ref.chat.busy, true);
});

test("old Stop and Retry callbacks cannot post after selection changes, including a same-ID return", async (t) => {
  const io = transport();
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  await run(() => send(ref.chat, ref.chat.sendTarget, "first"));
  const oldRunning = ref.chat;
  await run(() => io.append("A", "turn_finished", { message_status: "stopped" }));
  const oldFinished = ref.chat;
  await run(() => ref.chat.openThread("B"));
  await run(() => ref.chat.openThread("A"));
  await run(() => oldRunning.stop());
  await run(() => oldFinished.retry());
  assert.equal(io.count("POST /api/turns/turn-1/stop"), 0);
  assert.equal(io.count("POST /api/turns/turn-1/retry"), 0);
});

test("Hosted logout followed by sign-in cannot reauthorize a target from the old session", async (t) => {
  const io = transport({ mode: "hosted" });
  const ref = await mount(t);
  const oldTarget = await run(() => ref.chat.openThread("A"));
  await run(() => ref.chat.signOut());
  await run(() => ref.chat.signIn("fixture-bearer"));
  const newTarget = await run(() => ref.chat.openThread("A"));
  await run(() => send(ref.chat, oldTarget, "stale"));
  assert.equal(io.posts().length, 0);
  assert.equal(await run(() => send(ref.chat, newTarget, "new")), "accepted");
});

test("main: a failed POST keeps the draft, stale handlers cannot duplicate, and edits survive acknowledgement", async (t) => {
  let gate = deferred();
  const io = transport({ turn: () => gate.promise });
  const ui = await mount(t, App);
  await select(ui, "A");
  await type(ui, "draft one");
  const staleSend = iconButton(ui, "Send");
  await enter(input(ui));
  await click(staleSend);
  const duplicate = io.posts().length;
  await run(() => gate.reject(outage));
  assert.equal(input(ui).props.value, "draft one", "failure did not acknowledge the draft");
  assert.equal(duplicate, 1);
  gate = deferred();
  await enter(input(ui));
  await type(ui, "edited while awaiting acknowledgement");
  await run(() => gate.resolve({ turn_id: "reply" }));
  assert.equal(input(ui).props.value, "edited while awaiting acknowledgement");
  assert.equal(io.posts().length, 2);
});

test("main: an in-flight submission cannot clear or block the same draft on a newer selection", async (t) => {
  const aGate = deferred();
  const bGate = deferred();
  const io = transport({ turn: (id) => id === "A" ? aGate.promise : bGate.promise });
  const ui = await mount(t, App);
  await select(ui, "A");
  await type(ui, "parked across selections");
  await enter(input(ui));
  await select(ui, "B");
  const draftOnB = input(ui).props.value;
  await enter(input(ui));
  await run(() => aGate.resolve({ turn_id: "old" }));
  assert.equal(draftOnB, "parked across selections");
  assert.equal(input(ui).props.value, "parked across selections", "the old acknowledgement did not clear B");
  assert.deepEqual(io.posts().map(({ route }) => route), ["POST /api/threads/A/turns", "POST /api/threads/B/turns"]);
  await run(() => bGate.resolve({ turn_id: "new" }));
  assert.equal(input(ui).props.value, "");
});

test("overlay: one empty Send creates and dispatches only to its exact ready selection", async (t) => {
  const gate = deferred();
  const io = transport({ ids: [], snapshot: () => gate.promise });
  const ui = await mount(t, OverlayPanel);
  await type(ui, "overlay draft");
  const staleSend = iconButton(ui, "Send");
  await enter(input(ui));
  await click(staleSend);
  const draftWhileOpening = input(ui).props.value;
  await run(() => gate.resolve(snapshot("NEW")));
  assert.equal(draftWhileOpening, "overlay draft", "no draft clear before acknowledgement");
  assert.equal(io.count("POST /api/threads"), 1);
  assert.deepEqual(io.posts().map(({ route, args }) => [route, args.body.text]),
    [["POST /api/threads/NEW/turns", "overlay draft"]]);
  assert.equal(input(ui).props.value, "");
});

test("a create response superseded by a selection cannot open or dispatch to either thread", async (t) => {
  const createGate = deferred();
  const io = transport({ ids: [], create: createGate });
  const ref = await mount(t);
  const created = await start(() => ref.chat.newChat());
  await run(() => ref.chat.openThread("B"));
  await run(() => createGate.resolve());
  const target = await run(() => created.pending);
  if (target) await run(() => send(ref.chat, target, "stale create"));
  assert.equal(ref.chat.activeId, "B");
  assert.equal(io.count("GET /api/threads/NEW"), 0);
  assert.equal(io.posts().length, 0);
});

test("overlay auto-resume never creates a second thread while its existing thread is unready", async (t) => {
  const gate = deferred();
  const io = transport({ ids: ["A"], snapshot: () => gate.promise });
  const ui = await mount(t, OverlayPanel);
  await type(ui, "parked");
  const disabled = iconButton(ui, "Send").props.disabled;
  await enter(input(ui));
  const parked = input(ui).props.value;
  await run(() => gate.resolve(snapshot("A")));
  assert.equal(parked, "parked");
  assert.equal(disabled, true);
  assert.equal(io.count("POST /api/threads"), 0);
  assert.equal(io.posts().length, 0, "readiness never replays an old click");
});

test("main Retry and overlay focus recover native registration without auto-sending", async (t) => {
  for (const Component of [App, OverlayPanel]) {
    let opens = 0;
    const io = transport({ open: () => { if (++opens === 1) throw outage; } });
    const ui = await mount(t, Component);
    if (Component === App) await select(ui, "A");
    await type(ui, "retained");
    if (Component === App) {
      const retry = ui.view.root.findAllByType(Button).find((node) => node.props.children === "Retry");
      assert.ok(retry, "main stream failure exposes Retry");
      await click(retry);
    } else {
      await run(() => globalThis.dispatchFocus({ payload: true }));
    }
    assert.equal(opens, 2);
    assert.equal(io.posts().length, 0);
    assert.equal(input(ui).props.value, "retained");
    assert.equal(iconButton(ui, "Send").props.disabled, false);
    await ui.unmount();
  }
});

test("overlay: retained empty Send cannot cross Hosted empty session A→B", async (t) => {
  let signedIn = true;
  const io = transport({
    mode: "hosted",
    list: () => {
      if (!signedIn) throw { ...outage, status: 401 };
      return { threads: [] };
    },
  });
  const ui = await mount(t, OverlayPanel);
  await type(ui, "same empty draft");
  const staleSend = iconButton(ui, "Send").props.onClick;
  signedIn = false;
  await run(() => globalThis.dispatchFocus({ payload: true }));
  assert.equal(input(ui).props.placeholder, "Sign in from the full app");
  signedIn = true;
  await run(() => globalThis.dispatchFocus({ payload: true }));
  assert.equal(input(ui).props.placeholder, "Ask Kelp…");
  await run(staleSend);
  assert.equal(io.count("POST /api/threads"), 0);
  assert.equal(io.posts().length, 0);
  assert.equal(input(ui).props.value, "same empty draft");
  await click(iconButton(ui, "Send"));
  assert.equal(io.count("POST /api/threads"), 1);
  assert.deepEqual(io.posts().map(({ args }) => args.body.text), ["same empty draft"]);
});

test("main focus refreshes list titles and a healthy same-ID history click refreshes snapshot and registration", async (t) => {
  let title = "A";
  let history = snapshot("A");
  const io = transport({
    list: () => ({ threads: [{ ...thread("A"), title }] }),
    snapshot: () => history,
  });
  const ui = await mount(t, App);
  await select(ui, "A");
  await type(ui, "parked across history refresh");
  title = "Title from overlay";
  history = { ...snapshot("A", 1, [assistant]), thread: { ...thread("A"), active_turn_id: null } };
  const listsBefore = io.count("GET /api/threads");
  await run(() => windowHandlers.get("focus")?.());
  assert.equal(io.count("GET /api/threads") - listsBefore, 1);
  assert.equal(ui.view.root.findAllByType(MessageBody).length, 0, "list data is not transcript authority");
  await select(ui, title);
  assert.equal(io.count("GET /api/threads/A"), 2);
  assert.deepEqual(io.calls.filter(({ route }) => route === "bridge_open_stream").map(({ args }) => args),
    [{ threadId: "A", after: 0 }, { threadId: "A", after: 1 }]);
  assert.equal(io.count("bridge_close_stream"), 0);
  assert.equal(renderedAnswer(ui), ANSWER);
  assert.equal(io.posts().length, 0);
  assert.equal(input(ui).props.value, "parked across history refresh");
});

test("same-ID refresh cannot overwrite frames applied during its held snapshot", async (t) => {
  const gate = deferred();
  let gets = 0;
  const io = transport({ snapshot: () => ++gets === 1 ? snapshot("A") : gate.promise });
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  const refresh = await start(() => ref.chat.openThread("A"));
  await run(() => {
    io.append("A", "turn_started", { turn_id: "from-newer-frame" });
    io.append("A", "message_created", { message: assistant });
  });
  await run(() => gate.resolve({ ...snapshot("A", 1), thread: { ...thread("A"), active_turn_id: null } }));
  await run(() => refresh.pending);
  assert.equal(gets, 2);
  assert.equal(ref.chat.busy, true);
  assert.equal(ref.chat.turnId, "from-newer-frame");
  assert.deepEqual(ref.chat.messages, [assistant]);
  assert.equal(io.calls.filter(({ route }) => route === "bridge_open_stream").at(-1).args.after, 2);
  assert.equal(io.count("bridge_close_stream"), 0);
});

test("snapshot restores Stop after turn_started is already behind the replay cursor", async (t) => {
  const io = transport({
    snapshot: () => ({
      ...snapshot("A", 2, [assistant]),
      thread: { ...thread("A"), active_turn_id: "known-running" },
    }),
  });
  const ui = await mount(t, App);
  io.append("A", "turn_started", { turn_id: "known-running" });
  io.append("A", "message_created", { message: assistant });
  await select(ui, "A");
  assert.equal(renderedAnswer(ui), ANSWER);
  assert.ok(iconButton(ui, "Stop"));
  await click(iconButton(ui, "Stop"));
  assert.equal(io.count("POST /api/turns/known-running/stop"), 1);
  assert.equal(io.calls.find(({ route }) => route === "bridge_open_stream").args.after, 2);
});

test("a rejected Hosted replacement preserves the committed running chat and invalidates old actions", async (t) => {
  const gate = deferred();
  let gets = 0;
  const io = transport({
    mode: "hosted",
    signIn: () => gate.promise,
    snapshot: () => ++gets === 1 ? snapshot("A") : snapshot("A", 2, [assistant]),
  });
  const ref = await mount(t);
  const original = await run(() => ref.chat.openThread("A"));
  await run(() => {
    io.append("A", "turn_started", { turn_id: "committed-running" });
    io.append("A", "message_created", { message: assistant });
  });
  const stale = ref.chat;
  const attempt = await start(() => ref.chat.signIn("invalid-replacement"));
  const pendingView = ref.chat;
  await run(stale.stop);
  await run(() => gate.reject({ ...outage, status: 401 }));
  assert.equal(await run(() => attempt.pending), false);
  assert.equal(pendingView.activeId, "A");
  assert.deepEqual(pendingView.messages, [assistant]);
  assert.equal(pendingView.sendTarget, null);
  assert.equal(io.count("bridge_close_stream"), 0);
  assert.equal(ref.chat.phase, "ready");
  assert.equal(ref.chat.activeThread.title, "A");
  assert.equal(ref.chat.turnId, "committed-running");
  assert.equal(ref.chat.busy, true, "legacy snapshot without lifecycle does not erase known Stop");
  assert.notEqual(ref.chat.sendTarget, original);
  await run(stale.stop);
  assert.equal(io.count("POST /api/turns/committed-running/stop"), 0);
  await run(ref.chat.stop);
  assert.equal(io.count("POST /api/turns/committed-running/stop"), 1);
  await run(() => io.append("A", "turn_finished", { message_status: "stopped" }));
  assert.equal(await run(() => send(stale, original, "stale send")), "blocked");
  assert.equal(io.posts().length, 0);
});

test("an empty draft handler dies when a selection reservation returns to empty", async (t) => {
  const gate = deferred();
  const io = transport({ ids: [], create: gate });
  let probe;
  function DraftProbe() {
    const chat = useChat();
    const draft = useChatDraft(chat);
    probe = { chat, draft, send: () => draft.submitDraft(null, "emptyCreateTarget" in chat
      ? chat.emptyCreateTarget : () => chat.newChat({ onlyIfEmpty: true })) };
    return null;
  }
  await mount(t, DraftProbe);
  await run(() => probe.draft.setDraft("same draft across reservation"));
  const sendBeforeReservation = probe.send;
  const create = await start(() => probe.chat.newChat());
  await run(() => gate.reject(outage));
  await run(() => create.pending);
  await run(sendBeforeReservation);
  assert.equal(io.count("POST /api/threads"), 1, "only the explicit reservation invoked create");
  assert.equal(probe.draft.draft, "same draft across reservation");
  assert.equal(io.posts().length, 0);
});

test("an empty draft handler dies across list eligibility churn without a selection change", async (t) => {
  let ids = [];
  const io = transport({ list: () => ({ threads: ids.map(thread) }) });
  let probe;
  function DraftProbe() {
    const chat = useChat();
    const draft = useChatDraft(chat);
    probe = { chat, draft, send: () => draft.submitDraft(null, "emptyCreateTarget" in chat
      ? chat.emptyCreateTarget : () => chat.newChat({ onlyIfEmpty: true })) };
    return null;
  }
  await mount(t, DraftProbe);
  await run(() => probe.draft.setDraft("same draft across list churn"));
  const beforeListChange = probe.send;
  ids = ["A"];
  await run(probe.chat.refreshThreads);
  assert.equal(probe.chat.activeId, null);
  ids = [];
  await run(probe.chat.refreshThreads);
  await run(beforeListChange);
  assert.equal(io.count("POST /api/threads"), 0);
  assert.equal(probe.draft.draft, "same draft across list churn");
  await run(probe.send);
  assert.equal(io.count("POST /api/threads"), 1);
  assert.equal(io.posts().length, 1);
});

test("a fresh empty Send does not wait for an obsolete create in the replaced Hosted session", async (t) => {
  const gate = deferred();
  let creates = 0;
  const io = transport({
    mode: "hosted",
    ids: [],
    create: () => ++creates === 1 ? gate.promise : undefined,
  });
  let probe;
  function DraftProbe() {
    const chat = useChat();
    const draft = useChatDraft(chat);
    probe = { chat, draft, send: () => draft.submitDraft(null, "emptyCreateTarget" in chat
      ? chat.emptyCreateTarget : () => chat.newChat({ onlyIfEmpty: true })) };
    return null;
  }
  await mount(t, DraftProbe);
  await run(() => probe.draft.setDraft("same draft, new session"));
  const old = await start(probe.send);
  await run(() => probe.chat.signIn("replacement"));
  await run(probe.send);
  const postsWhileOldCreateHeld = io.posts().map(({ args }) => args.body.text);
  await run(() => gate.resolve());
  await run(() => old.pending);
  assert.deepEqual(postsWhileOldCreateHeld, ["same draft, new session"]);
  assert.equal(io.count("POST /api/threads"), 2);
  assert.equal(io.posts().length, 1, "the stale create result never dispatches");
  assert.equal(probe.draft.draft, "");
});

test("overlapping main focus notifications share the effective list read", async (t) => {
  const gate = deferred();
  let holdList = false;
  const io = transport({ list: () => holdList ? gate.promise : { threads: [thread("A")] } });
  const ui = await mount(t, App);
  await select(ui, "A");
  holdList = true;
  const before = io.count("GET /api/threads");
  await run(() => {
    windowHandlers.get("focus")?.();
    windowHandlers.get("focus")?.();
  });
  const whileHeld = io.count("GET /api/threads") - before;
  await run(() => gate.resolve({ threads: [{ ...thread("A"), title: "Refreshed once" }] }));
  assert.equal(whileHeld, 1);
  assert.equal(io.count("GET /api/threads") - before, 1);
  assert.equal(ui.view.root.findByType(ListItemButton).props.children.props.primary, "Refreshed once");
});

test("snapshot does not authorize Stop on a malformed active_turn_id", async (t) => {
  const io = transport({
    snapshot: () => ({ ...snapshot("A", 2), thread: { ...thread("A"), active_turn_id: { id: "other" } } }),
  });
  const ref = await mount(t);
  const target = await run(() => ref.chat.openThread("A"));
  assert.equal(target, null);
  assert.equal(ref.chat.busy, false);
  assert.equal(ref.chat.turnId, null);
  assert.equal(io.count("bridge_open_stream"), 0);
});

test("same-ID snapshot reconciles an ended turn, then the replacement stream applies post-cursor lifecycle", async (t) => {
  let gets = 0;
  const io = transport({
    holdHeaders: true,
    snapshot: () => ++gets === 1
      ? { ...snapshot("A", 1), thread: { ...thread("A"), active_turn_id: "previous" } }
      : { ...snapshot("A", 2), thread: { ...thread("A"), active_turn_id: null } },
  });
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  io.append("A", "turn_started", { turn_id: "previous" });
  io.append("A", "turn_finished", { message_status: "stopped" });
  io.append("A", "turn_started", { turn_id: "after-snapshot" });
  await run(() => ref.chat.openThread("A"));
  assert.equal(ref.chat.busy, false);
  assert.equal(ref.chat.turnId, null);
  await run(() => io.header("A"));
  assert.equal(ref.chat.busy, true);
  assert.equal(ref.chat.turnId, "after-snapshot");
  assert.deepEqual(io.calls.filter(({ route }) => route === "bridge_open_stream").map(({ args }) => args.after), [1, 2]);
});

test("main preserves its typed draft and working Stop while Hosted replacement is rejected", async (t) => {
  const gate = deferred();
  const io = transport({
    mode: "hosted",
    ids: ["A"],
    signIn: () => gate.promise,
    snapshot: () => snapshot("A", 0, [assistant]),
  });
  const ui = await mount(t, App);
  await select(ui, "A");
  await run(() => io.append("A", "turn_started", { turn_id: "active" }));
  await type(ui, "keep after failed replacement");
  await run(() => io.emit("chat-stream-state", { threadId: "A", state: "error" }));
  const signIn = () => ui.view.root.findAllByType(Button).filter((node) => node.props.children === "Sign in");
  assert.equal(signIn().length, 2, "one error action in addition to the dialog submit");
  await click(signIn()[0]);
  const bearer = ui.view.root.find((node) => node.props.label === "Kelp owner bearer");
  await run(() => bearer.props.onChange({ target: { value: "replacement" } }));
  const oldStop = iconButton(ui, "Stop").props.onClick;
  await click(signIn().at(-1));
  const pendingStop = iconButton(ui, "Stop")?.props;
  await run(() => gate.reject({ ...outage, status: 401 }));
  assert.equal(input(ui).props.value, "keep after failed replacement");
  assert.ok(iconButton(ui, "Stop"), "the old committed running turn still owns Stop");
  assert.equal(renderedAnswer(ui), ANSWER);
  assert.equal(pendingStop?.disabled, true);
  await run(oldStop);
  await run(pendingStop.onClick);
  assert.equal(io.count("POST /api/turns/active/stop"), 0);
  await click(iconButton(ui, "Stop"));
  assert.equal(io.count("POST /api/turns/active/stop"), 1);
  assert.equal(io.posts().length, 0);
});

test("accepted Hosted replacement retires the old projection only on acceptance", async (t) => {
  const gate = deferred();
  let session = "A";
  const io = transport({
    mode: "hosted", signIn: () => gate.promise,
    list: () => ({ threads: [thread(session)] }),
    snapshot: (id) => snapshot(id, 0, id === "A" ? [assistant] : []),
  });
  const ref = await mount(t);
  const target = await run(() => ref.chat.openThread("A"));
  const attempt = await start(() => ref.chat.signIn("replacement"));
  assert.equal(ref.chat.activeId, "A");
  assert.deepEqual(ref.chat.messages, [assistant]);
  assert.equal(io.count("bridge_close_stream"), 0);
  session = "B";
  await run(() => gate.resolve({ ok: true }));
  assert.equal(await run(() => attempt.pending), true);
  assert.equal(ref.chat.activeId, null);
  assert.deepEqual(ref.chat.threads.map(({ id }) => id), ["B"]);
  assert.deepEqual(ref.chat.messages, []);
  await run(() => ref.chat.openThread("B"));
  assert.equal(await run(() => send(ref.chat, target, "stale")), "blocked");
  assert.deepEqual(io.calls.filter(({ route }) => route === "bridge_open_stream").map(({ args }) => args.threadId), ["A", "B"]);
});

for (const wasRunning of [true, false]) {
  test(`legacy reauth snapshot replays a missed turn ${wasRunning ? "finish" : "start"} without duplicating text`, async (t) => {
    let history = { ...snapshot("A", 0, [assistant]), thread: { ...thread("A"), active_turn_id: null } };
    const io = transport({
      mode: "hosted",
      snapshot: () => history,
      signIn: () => Promise.reject({ ...outage, status: 401 }),
    });
    const ref = await mount(t);
    await run(() => ref.chat.openThread("A"));
    await run(() => io.append("A", wasRunning ? "turn_started" : "message_created",
      wasRunning ? { turn_id: "running-before-loss" } : { message: assistant }));
    await run(() => io.emit("chat-stream-state", { threadId: "A", state: "error" }));
    assert.equal(ref.chat.busy, wasRunning);
    assert.equal(ref.chat.sendTarget, null);

    io.append("A", "token_delta", { message_id: "m1", text: " while disconnected" });
    io.append("A", wasRunning ? "turn_finished" : "turn_started",
      wasRunning ? { message_status: "stopped" } : { turn_id: "started-during-loss" });
    history = snapshot("A", 3, [{ ...assistant, blocks: [{ type: "text", text: `${ANSWER} while disconnected` }] }]);
    io.holdBody();
    assert.equal(await run(() => ref.chat.signIn("rejected")), false);
    assert.equal(ref.chat.sendTarget, null, "native open acknowledgement alone cannot authorize turn actions");
    await run(() => io.emit("chat-event", {
      threadId: "A", id: "3", event: "turn_started", data: { turn_id: "out-of-order" },
    }));
    assert.equal(ref.chat.sendTarget, null, "a later sequence cannot jump the lifecycle cursor over a missing frame");
    await run(ref.chat.stop);
    await run(ref.chat.retry);
    await run(() => ref.chat.decide("old-approval", "approve"));
    assert.equal(io.count("POST /api/turns/running-before-loss/stop"), 0);
    assert.equal(io.count("POST /api/turns/running-before-loss/retry"), 0);
    assert.equal(io.count("POST /api/approvals/old-approval/decision"), 0);
    await run(() => io.releaseBody("A"));

    assert.equal(ref.chat.busy, !wasRunning, wasRunning ? "the stale Stop must go away" : "the new Stop must appear");
    assert.equal(ref.chat.lastMessageText(ref.chat.messages[0]), `${ANSWER} while disconnected`);
    assert.equal(ref.chat.turnStatus, wasRunning ? "stopped" : null);
    assert.deepEqual(io.calls.filter(({ route }) => route === "bridge_open_stream").map(({ args }) => args.after), [0, 1]);
    await run(ref.chat.stop);
    assert.equal(io.count("POST /api/turns/running-before-loss/stop"), 0);
    assert.equal(io.count("POST /api/turns/started-during-loss/stop"), wasRunning ? 0 : 1);
    assert.equal(io.posts().length, 0);
  });
}

test("a dirty GET's obsolete 401 does not sign out ahead of the trailing read", async (t) => {
  const old = deferred();
  let reads = 0;
  const io = transport({ mode: "hosted", list: () => ++reads === 2 ? old.promise : { threads: [thread("A")] } });
  const probe = await mount(t);
  const { pending } = await start(() => probe.chat.refreshThreads());
  await start(() => probe.chat.refreshThreads(true));
  await run(() => old.reject({ status: 401, code: "unauthorized" }));
  assert.equal(await pending, true);
  assert.equal(io.count("GET /api/threads"), 3);
  assert.equal(probe.chat.phase, "ready");
});

test("a create admitted before rejected Hosted auth invalidates the retained list without reopening", async (t) => {
  const auth = deferred();
  const create = deferred();
  const io = transport({ mode: "hosted", create, signIn: () => auth.promise });
  const probe = await mount(t);
  await run(() => probe.chat.openThread("A"));
  const creation = await start(() => probe.chat.newChat());
  await run(() => probe.chat.openThread("B"));
  const attempt = await start(() => probe.chat.signIn("rejected"));
  await run(() => create.resolve());
  assert.equal(await creation.pending, null);
  assert.equal(io.count("GET /api/threads"), 1);
  await run(() => auth.reject({ ...outage, status: 401 }));
  assert.equal(await attempt.pending, false);
  assert.deepEqual(probe.chat.threads.map(({ id }) => id), ["NEW"]);
  assert.equal(probe.chat.activeId, "B");
});

for (const malformed of [{ has_more: "false" }, { messages: [assistant, assistant] }]) {
  test(`malformed snapshot ${Object.keys(malformed)[0]} cannot advance a transcript watermark`, async (t) => {
    let history = snapshot("A", 0, [assistant]);
    const io = transport({ snapshot: () => history });
    const probe = await mount(t);
    await run(() => probe.chat.openThread("A"));
    history = { ...snapshot("A", 10, []), ...malformed };
    assert.equal(await run(() => probe.chat.openThread("A")), null);
    assert.equal(probe.chat.failure?.code, "invalid_chat_snapshot");
    assert.deepEqual(probe.chat.messages, [assistant]);
    assert.equal(io.count("bridge_open_stream"), 1);
  });
}

test("main removes Stop when a rejected Hosted replacement replays a missed finish", async (t) => {
  const gate = deferred();
  let history = snapshot("A", 0, [assistant]);
  const io = transport({ mode: "hosted", ids: ["A"], signIn: () => gate.promise, snapshot: () => history });
  const ui = await mount(t, App);
  await select(ui, "A");
  await run(() => io.append("A", "turn_started", { turn_id: "running" }));
  assert.ok(iconButton(ui, "Stop"));
  await run(() => io.emit("chat-stream-state", { threadId: "A", state: "error" }));
  io.append("A", "token_delta", { message_id: "m1", text: " and finished" });
  io.append("A", "turn_finished", { message_status: "complete" });
  history = snapshot("A", 3, [{ ...assistant, blocks: [{ type: "text", text: `${ANSWER} and finished` }] }]);

  const signIn = () => ui.view.root.findAllByType(Button).filter((node) => node.props.children === "Sign in");
  await click(signIn()[0]);
  const bearer = ui.view.root.find((node) => node.props.label === "Kelp owner bearer");
  await run(() => bearer.props.onChange({ target: { value: "replacement" } }));
  await click(signIn().at(-1));
  await run(() => gate.reject({ ...outage, status: 401 }));
  assert.ok(!iconButton(ui, "Stop"), "Stop must disappear once the selected turn is known finished");
  assert.equal(renderedAnswer(ui), `${ANSWER} and finished`);
  assert.equal(io.posts().length, 0);
});

test("an initial legacy snapshot starts at its own cursor without reviving an earlier turn", async (t) => {
  const io = transport({ mode: "hosted", snapshot: () => snapshot("A", 1, [assistant]) });
  io.append("A", "turn_started", { turn_id: "unproven-on-initial-selection" });
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  assert.equal(ref.chat.busy, false);
  assert.equal(ref.chat.turnId, null);
  assert.equal(io.calls.find(({ route }) => route === "bridge_open_stream").args.after, 1);
});

test("a thread_updated frame replayed below a legacy transcript cursor still refreshes the history title", async (t) => {
  let history = snapshot("A", 0, [assistant]);
  let title = "A";
  const io = transport({
    mode: "hosted",
    list: () => ({ threads: [{ ...thread("A"), title }] }),
    snapshot: () => history,
    signIn: () => Promise.reject({ ...outage, status: 401 }),
  });
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  await run(() => io.emit("chat-stream-state", { threadId: "A", state: "error" }));
  io.append("A", "thread_updated", {});
  history = snapshot("A", 1, [assistant]);
  title = "Renamed while disconnected";
  await run(() => ref.chat.signIn("rejected"));
  assert.equal(ref.chat.activeThread.title, "Renamed while disconnected");
  assert.equal(io.count("GET /api/threads"), 2);
});

test("a capped same-ID refresh preserves only the older prefix and updates overlapping messages", async (t) => {
  const older = { id: "older", role: "user", blocks: [{ type: "text", text: "Keep this older question" }] };
  const revised = { ...assistant, blocks: [{ type: "text", text: "Revised on the server" }] };
  const newest = { ...assistant, id: "newest" };
  let history = snapshot("A", 0, [older, assistant]);
  const io = transport({
    mode: "hosted",
    snapshot: (id) => id === "A" ? history : { ...snapshot(id, 0, [newest]), has_more: true },
  });
  const ref = await mount(t);
  await run(() => ref.chat.openThread("A"));
  await run(ref.chat.injectComputerCard);
  const card = ref.chat.messages.at(-1);

  history = { ...snapshot("A", 1, [revised, newest]), has_more: true };
  await run(() => ref.chat.openThread("A"));
  assert.deepEqual(ref.chat.messages, [older, revised, newest, card]);

  const disjoint = { ...assistant, id: "disjoint" };
  history = { ...snapshot("A", 2, [disjoint]), has_more: true };
  await run(() => ref.chat.openThread("A"));
  assert.deepEqual(ref.chat.messages, [older, revised, newest, disjoint, card]);

  history = snapshot("A", 2, [newest]);
  await run(() => ref.chat.openThread("A"));
  assert.deepEqual(ref.chat.messages, [newest, card], "a complete snapshot replaces the old prefix");

  await run(() => ref.chat.openThread("B"));
  assert.deepEqual(ref.chat.messages, [newest], "a capped page in a new selection inherits neither prefix nor card");
  await run(() => ref.chat.openThread("A"));
  assert.deepEqual(ref.chat.messages, [newest, card]);
  assert.equal(await run(() => ref.chat.signIn("accepted")), true);
  history = { ...snapshot("A", 0, [revised]), has_more: true };
  await run(() => ref.chat.openThread("A"));
  assert.deepEqual(ref.chat.messages, [revised], "a different committed identity does not inherit even the same ID's prefix or card");
  assert.equal(io.posts().length, 0);
});

for (const mutation of ["create", "thread_updated"]) {
  test(`list read invalidated by ${mutation} performs exactly one trailing read`, async (t) => {
    const oldRead = deferred();
    const freshRead = deferred();
    let reads = 0;
    const io = transport({ list: () => {
      reads += 1;
      return reads === 1 ? { threads: [thread("A")] } : reads === 2 ? oldRead.promise : freshRead.promise;
    } });
    const ref = await mount(t);
    await run(() => ref.chat.openThread("A"));
    const focused = await start(() => ref.chat.recover());
    assert.equal(io.count("GET /api/threads"), 2);

    if (mutation === "create") {
      await run(ref.chat.newChat);
      assert.equal(ref.chat.activeId, "NEW");
    } else {
      await run(() => {
        io.append("A", "thread_updated", {});
        io.append("A", "thread_updated", {});
      });
    }
    const anotherFocus = await start(() => ref.chat.recover());
    assert.equal(io.count("GET /api/threads"), 2, "no overlapping read");
    await run(() => oldRead.resolve({ threads: [{ ...thread("A"), title: "Captured before mutation" }] }));
    const readsAfterOld = io.count("GET /api/threads");
    const rowsAfterOld = ref.chat.threads;
    const freshRows = mutation === "create" ? [thread("NEW"), thread("A")] : [{ ...thread("A"), title: "Fresh title" }];
    await run(() => freshRead.resolve({ threads: freshRows }));
    await run(() => Promise.all([focused.pending, anotherFocus.pending]));

    assert.equal(readsAfterOld, 3, "a pre-mutation GET cannot consume the invalidation");
    assert.deepEqual(rowsAfterOld, [thread("A")], "the obsolete response never replaces the existing rows");
    assert.deepEqual(ref.chat.threads, freshRows);
    assert.equal(io.count("GET /api/threads"), 3);
  });
}

for (const [label, messages] of [
  ["missing messages", undefined],
  ["null messages", null],
  ["invalid message id", [{ ...assistant, id: 99 }]],
  ["invalid message role", [{ ...assistant, role: "system" }]],
  ["non-array blocks", [{ ...assistant, blocks: {} }]],
  ["invalid block entry", [{ ...assistant, blocks: [null] }]],
  ["invalid text block", [{ ...assistant, blocks: [{ type: "text", text: {} }] }]],
  ["invalid approval block", [{ ...assistant, blocks: [{ type: "approval", approval: null }] }]],
  ["invalid artifact block", [{ ...assistant, blocks: [{ type: "artifact", artifact: { filename: { toString: null } } }] }]],
]) {
  test(`snapshot with ${label} cannot erase or advance installed history`, async (t) => {
    let history = snapshot("A", 0, [assistant]);
    const io = transport({ snapshot: () => history });
    const ref = await mount(t);
    const target = await run(() => ref.chat.openThread("A"));
    history = { ...snapshot("A", 99), thread: { ...thread("A"), active_turn_id: "untrusted" } };
    if (messages === undefined) delete history.messages;
    else history.messages = messages;

    assert.equal(await run(() => ref.chat.openThread("A")), null);
    assert.equal(ref.chat.failure.code, "invalid_chat_snapshot");
    assert.equal(ref.chat.failure.message, "The chat history could not be loaded.");
    assert.deepEqual(ref.chat.messages, [assistant]);
    assert.equal(ref.chat.busy, false);
    assert.equal(ref.chat.sendTarget, null);
    assert.equal(io.count("bridge_open_stream"), 1);
    assert.equal(await run(() => send(ref.chat, target, "stale dispatch")), "blocked");
    assert.equal(io.posts().length, 0);

    await run(() => ref.chat.recover());
    assert.deepEqual(io.calls.filter(({ route }) => route === "bridge_open_stream").map(({ args }) => args.after), [0, 0]);
  });
}

test("one explicit Retry after an initial bridge_backend failure recovers Hosted with a tagged read", async (t) => {
  let backends = 0;
  const io = transport({
    mode: "hosted",
    ids: ["A", "B"],
    backend: () => {
      backends += 1;
      if (backends === 1) throw outage;
      return "hosted";
    },
  });
  const ui = await mount(t, App);
  assert.ok(button(ui, "Retry"), "the initial mode failure exposes Retry");
  assert.equal(io.count("GET /api/threads"), 0);
  await click(button(ui, "Retry"));
  assert.equal(backends, 2);
  assert.equal(io.count("GET /api/threads"), 1);
  assert.equal(io.calls.find(({ route }) => route === "GET /api/threads").args.expectedGeneration, "1");
  const generationAt = io.calls.findIndex(({ route }) => route === "bridge_hosted_session_generation");
  const listAt = io.calls.findIndex(({ route }) => route === "GET /api/threads");
  assert.ok(generationAt >= 0 && generationAt < listAt, "metadata precedes the first Hosted read");
  assert.equal(button(ui, "Retry"), undefined);
  assert.deepEqual(ui.view.root.findAllByType(ListItemButton).map((node) => node.props.children.props.primary), ["A", "B"]);
});

test("one explicit Local Retry after a bridge_backend failure stays untagged", async (t) => {
  let backends = 0;
  const io = transport({
    backend: () => {
      backends += 1;
      if (backends === 1) throw outage;
      return "local";
    },
  });
  const ui = await mount(t, App);
  await click(button(ui, "Retry"));
  assert.equal(backends, 2);
  assert.equal(io.count("GET /api/threads"), 1);
  assert.equal(io.calls.find(({ route }) => route === "GET /api/threads").args.expectedGeneration, undefined);
  assert.equal(io.count("bridge_hosted_session_generation"), 0);
  assert.equal(button(ui, "Retry"), undefined);
});

test("recovering backend metadata does not carry a stale mode error into Hosted sign-in", async (t) => {
  let attempts = 0;
  transport({
    mode: "hosted",
    backend: () => {
      if (attempts++ === 0) throw outage;
      return "hosted";
    },
    list: () => { throw { status: 401, code: "unauthorized", message: "signed out" }; },
  });
  const ref = await mount(t);
  assert.equal(ref.chat.failure?.code, "unknown_backend_mode");
  await run(() => ref.chat.recover());
  assert.equal(ref.chat.phase, "signed-out");
  assert.equal(ref.chat.failure, null);
});

test("one overlay summon after an initial bridge_backend failure recovers Hosted before any read", async (t) => {
  let backends = 0;
  const io = transport({
    mode: "hosted",
    ids: [],
    backend: () => {
      backends += 1;
      if (backends === 1) throw outage;
      return "hosted";
    },
  });
  const ui = await mount(t, OverlayPanel);
  assert.equal(input(ui).props.placeholder, "Kelp is unavailable");
  assert.equal(io.count("GET /api/threads"), 0);
  await run(() => globalThis.dispatchFocus({ payload: true }));
  assert.equal(backends, 2);
  assert.equal(io.count("GET /api/threads"), 1);
  assert.equal(io.calls.find(({ route }) => route === "GET /api/threads").args.expectedGeneration, "1");
  const generationAt = io.calls.findIndex(({ route }) => route === "bridge_hosted_session_generation");
  const listAt = io.calls.findIndex(({ route }) => route === "GET /api/threads");
  assert.ok(generationAt >= 0 && generationAt < listAt);
  assert.equal(input(ui).props.placeholder, "Ask Kelp…");
});

test("a stalled legacy lifecycle gap exposes fixed waiting and one Retry re-registers before replay", async (t) => {
  let history = snapshot("A", 0, []);
  const io = transport({
    mode: "hosted",
    ids: ["A"],
    list: () => ({ threads: [thread("A")] }),
    snapshot: () => history,
  });
  const ui = await mount(t, App);
  await select(ui, "A");
  assert.equal(io.count("bridge_open_stream"), 1);
  io.holdBody();
  history = snapshot("A", 2, [assistant]);
  io.append("A", "turn_started", { turn_id: "caught-up" });
  io.append("A", "token_delta", { message_id: "m1", text: " late" });
  await select(ui, "A");
  assert.equal(io.count("bridge_open_stream"), 2);

  const waiting = () => ui.view.root.findAllByType(Alert)
    .find((node) => node.props.children === "Waiting for the live turn to catch up.");
  assert.ok(waiting(), "a stalled lifecycle gap is visible without a failure alert");
  assert.equal(iconButton(ui, "Stop"), undefined);
  assert.equal(iconButton(ui, "Send").props.disabled, true);
  const retry = button(ui, "Retry");
  assert.ok(retry, "the pending lifecycle gap exposes explicit Retry");

  await run(() => io.emit("chat-stream-state", { threadId: "A", state: "error", message: "Synthetic stream fault." }));
  assert.ok(ui.view.root.findAllByType(Alert).some((node) => node.props.children === "Synthetic stream fault."));
  assert.ok(button(ui, "Sign in"), "an actual stream fault still exposes Hosted recovery choices");
  assert.equal(iconButton(ui, "Stop"), undefined);
  assert.equal(iconButton(ui, "Send").props.disabled, true);

  await click(button(ui, "Retry"));
  assert.equal(io.count("bridge_open_stream"), 3, "one explicit Retry re-registers exactly once");
  assert.equal(io.count("bridge_close_stream"), 0, "same-ID recovery never closes the registration");
  assert.equal(io.count("GET /api/threads/A"), 2, "catch-up Retry does not replace the snapshot");
  assert.deepEqual(io.calls.filter(({ route }) => route === "bridge_open_stream").map(({ args }) => args.after), [0, 0, 0]);
  assert.ok(waiting(), "the barrier survives the replacement registration");
  assert.equal(iconButton(ui, "Stop"), undefined);
  assert.equal(iconButton(ui, "Send").props.disabled, true);
  assert.equal(io.posts().length, 0);
  assert.equal(io.count("POST /api/turns/caught-up/stop"), 0);
  assert.equal(io.count("POST /api/approvals/caught-up/decision"), 0);

  await run(() => io.releaseBody("A"));
  assert.equal(waiting(), undefined);
  assert.ok(iconButton(ui, "Stop"), "valid contiguous replay restores the known running turn");
  assert.equal(iconButton(ui, "Send"), undefined);
  await click(iconButton(ui, "Stop"));
  assert.equal(io.count("POST /api/turns/caught-up/stop"), 1);
  assert.equal(io.posts().length, 0);
});

test("Main same-generation focus after Hosted 401 stays signed-out, but a newer generation reconciles", async (t) => {
  let deny = false;
  const io = transport({
    mode: "hosted",
    list: () => deny
      ? Promise.reject({ status: 401, code: "unauthorized", message: "signed out" })
      : { threads: [thread("A")] },
  });
  const ui = await mount(t, App);
  const dialog = () => ui.view.root.findAllByType(Dialog).find((node) => "open" in node.props);
  assert.equal(dialog().props.open, false);
  deny = true;
  await run(() => windowHandlers.get("focus")());
  assert.equal(dialog().props.open, true);

  deny = false;
  const before = io.count("GET /api/threads");
  await run(() => windowHandlers.get("focus")());
  assert.equal(io.count("GET /api/threads"), before + 1);
  assert.equal(dialog().props.open, true, "same-generation list success must not resume signed-out");

  io.advance();
  await run(() => windowHandlers.get("focus")());
  assert.equal(dialog().props.open, false);
  assert.equal(io.calls.filter(({ route }) => route === "GET /api/threads").at(-1).args.expectedGeneration, "2");
});
