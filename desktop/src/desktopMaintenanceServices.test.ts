/// <reference types="node" />
/** 离线回归：渲染实际 DesktopChat 的元素树，不启动桌面、浏览器、进程或网络。
 * npm test:desktop-maintenance / CI 已接实际 node:test runner；仍未执行，不是已通过记录。
 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";
import * as ts from "typescript";
import { createClient, type ExmClient } from "../../client/src/api/client";
import { chatZh } from "../../client/src/chatZh";
import { contextPruningZh } from "../../client/src/i18n/contextPruning";
import { instructionsZh } from "../../client/src/i18n/instructions";
import { mediaZh } from "../../client/src/i18n/media";
import { peerZh } from "../../client/src/i18n/peer";
import { translateFrom } from "../../client/src/translate";
import type { Session } from "../../client/src/types";

const source = readFileSync(new URL("./DesktopChat.tsx", import.meta.url), "utf8");
const parsed = ts.createSourceFile("DesktopChat.tsx", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
const component = parsed.statements.find((node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && node.name?.text === "DesktopChat");
assert.ok(component, "必须渲染实际桌面组件，不能复制一份服务选择实现");
const compiled = ts.transpileModule(component.getText(parsed), {
  fileName: "DesktopChat.tsx",
  compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
}).outputText;
const projects = readFileSync(new URL("./projects.tsx", import.meta.url), "utf8");
const desktopTranslate = translateFrom(chatZh);
interface Element { type: unknown; props: Record<string, unknown>; key?: string }
const element = (type: unknown, props: Record<string, unknown>, key?: string): Element => ({ type, props, key });
const session = (extra: Partial<Session> = {}): Session => ({
  id: "original", title: "Original peer root", groupId: "peer-fixture", groupType: "peer", workspace: "/fixture/original",
  status: "active", running: false, createdAt: "2026-01-01T00:00:00Z", updatedAt: "2026-01-01T00:00:00Z",
  ledger: { task: { goal: "fixture", acceptance: [], constraints: [], forbidden: [], priorities: [] }, evidence: { confirmed: [], gaps: [] }, risk: { openAssertions: [], impact: [], revertPaths: [], blockers: [] } },
  ...extra,
});
const maintenance = ["ContextPruningPanel", "InstructionMemoryPanel", "MediaDeliveryPanel", "PeerBoard"] as const;

function render(client: ExmClient, selectedSession: Session, currentSessionId = selectedSession.id, selectionRevision = 12, sessionLoading = false) {
  const state = { selectedSession, sessionId: currentSessionId, sessionSelectionRevision: selectionRevision, sessionLoading, messages: [], running: false,
    liveOrch: "", liveThinking: "", liveParts: {}, runToolCalls: [], runProgress: null, terminalJobs: [], spawns: [], timeline: [], approvals: [],
    agents: [], drafts: {}, plan: null, superHalt: null, contextPruningVersion: 3, instructionMemoryVersion: 4, peerVersion: 5, mediaVersion: 6, wsConnected: true };
  const store = Object.assign(() => state, { getState: () => state, setState: () => assert.fail("Render must not mutate the project store") });
  const exports: Record<string, unknown> = {};
  const components = Object.fromEntries([...maintenance, "SuperAgentStatus", "PeerStartSelector", "FileMentionPopup", "Button", "Alert", "Select", "Modal",
    "Collapse", "Message", "MessageProcess", "ProcessSteps", "ToolCallList", "PlanCard", "RunActivityPanel", "ArrowUpOutlined", "PaperClipOutlined", "PauseOutlined"].map((name) => [name, name]));
  runInNewContext(compiled, {
    exports, ...components,
    require: (name: string) => { assert.equal(name, "react/jsx-runtime"); return { jsx: element, jsxs: element }; },
    Input: { TextArea: "TextArea" }, App: { useApp: () => ({ message: {}, modal: {} }) }, desktopTranslate,
    useProjectClient: () => ({ client, store }),
    useRef: (current: unknown) => ({ current }), useState: (value: unknown) => [typeof value === "function" ? value() : value, () => {}],
    useCallback: (callback: unknown) => callback, useMemo: (read: () => unknown) => read(), useEffect: () => {},
    useAttachments: () => ({ images: [] }), useChatStream: () => ({ bottomRef: { current: null }, stickRef: { current: true }, showBottomBtn: false }),
  });
  const root = (exports.DesktopChat as (props: unknown) => Element)({ onProject: () => {}, workspace: "/fixture/side-default", active: true, contextVersion: 0 });
  const nodes: Element[] = [];
  const visit = (value: unknown) => {
    if (Array.isArray(value)) { value.forEach(visit); return; }
    if (!value || typeof value !== "object" || !("type" in value) || !("props" in value)) return;
    const node = value as Element; nodes.push(node); visit(node.props.children);
  };
  visit(root);
  return nodes.filter((node) => maintenance.includes(node.type as typeof maintenance[number]));
}

function client(workspace = "/fixture/original") {
  // Construction is offline; no service method is called by this element-tree fixture.
  return createClient({ url: "https://offline.invalid", accessKey: () => "synthetic-key", workspace }, desktopTranslate);
}

test("DesktopChat passes the real top-level maintenance services, never undefined nested API properties", () => {
  const transport = client(); const nodes = render(transport, session());
  assert.equal(nodes.length, 4);
  for (const [index, service] of [transport.contextPruning, transport.instructions, transport.media, transport.peer].entries()) {
    assert.ok(service); assert.equal(nodes[index].props.api, service);
  }
  assert.equal(nodes[0].props.refreshVersion, 3); assert.equal(nodes[1].props.refreshVersion, 4);
  assert.equal(nodes[2].props.refreshVersion, 6); assert.equal(nodes[3].props.refreshVersion, 5);
});

test("Desktop maintenance always uses the original session and frozen workspace, including a missing original workspace", () => {
  for (const workspace of ["/fixture/original", undefined]) {
    const nodes = render(client(), session({ workspace })); assert.equal(nodes.length, 4);
    for (const node of nodes) {
      assert.equal(node.props.sessionId, "original"); assert.equal(node.props.workspace, workspace ?? "");
      assert.equal(node.props.connected, true); assert.equal(node.props.t, desktopTranslate);
      if (node.type !== "MediaDeliveryPanel") {
        assert.ok((node.key ?? "").includes("original:"), "The panel key retains its original session scope");
        assert.match(node.key ?? "", /:12$/, "Every non-media maintenance panel keys confirmations to the selection generation");
      }
    }
  }
  const original = session(); const transport = client();
  const before = render(transport, original, original.id, 12);
  const other = render(transport, session({ id: "other", workspace: "/fixture/other" }), "other", 13);
  const returned = render(transport, original, original.id, 14);
  for (const name of ["PeerBoard", "ContextPruningPanel", "InstructionMemoryPanel"]) {
    const first = before.find((node) => node.type === name), changed = other.find((node) => node.type === name), again = returned.find((node) => node.type === name);
    assert.ok(first && changed && again);
    assert.notEqual(first.key, changed.key); assert.notEqual(first.key, again.key, `${name}: A→B→A never revives an old control ticket`);
    assert.equal(first.props.api, again.props.api, "The fresh ticket still uses the same isolated client, not a second service implementation");
    assert.equal(again.props.sessionId, "original"); assert.equal(again.props.workspace, "/fixture/original");
  }
  const loading = render(transport, original, original.id, 13, true);
  assert.equal(loading.length, 1, "Media keeps its separate frozen draft lifecycle during selection loading");
  assert.equal(loading.some((node) => node.type !== "MediaDeliveryPanel"), false, "Selection loading unmounts all three non-media maintenance panels synchronously");
});

test("Desktop maintenance does not attach to mismatched, room-member or instance-evidence sessions", () => {
  assert.equal(render(client(), session(), "other").length, 0);
  assert.equal(render(client(), session({ collaborationId: "room" })).length, 0);
  assert.equal(render(client(), session({ parentSession: "root" })).length, 0);
  assert.equal(render(client(), session({ groupType: "hierarchical" })).some((node) => node.type === "PeerBoard"), false);
});

test("Independent desktop projects never share their maintenance service instances", () => {
  const a = render(client("/fixture/a"), session({ workspace: "/fixture/a" }));
  const b = render(client("/fixture/b"), session({ workspace: "/fixture/b" }));
  assert.equal(a.length, 4); assert.equal(b.length, 4);
  for (let index = 0; index < a.length; index++) {
    assert.notEqual(a[index].props.api, b[index].props.api);
    assert.equal(a[index].props.workspace, "/fixture/a"); assert.equal(b[index].props.workspace, "/fixture/b");
  }
});

test("The actual desktop translator reuses every peer, pruning, instruction and media safety entry instead of showing keys", () => {
  assert.match(projects, /export const desktopTranslate = translateFrom\(chatZh\)/);
  for (const dictionary of [peerZh, contextPruningZh, instructionsZh, mediaZh]) {
    for (const [key, value] of Object.entries(dictionary)) {
      assert.notEqual(desktopTranslate(key), key); assert.equal(desktopTranslate(key), value);
    }
  }
  for (const key of ["peer.manage", "peer.manageUnavailable", "peer.backToFlow", "peer.evidenceReadonly"]) {
    assert.notEqual(desktopTranslate(key), key, "The new management/evidence navigation safety hint must not appear as a key");
  }
});

test("GroupTypeControl declares the nested group API rather than treating ExmClient as a group service", () => {
  const control = readFileSync(new URL("../../client/src/components/GroupTypeControl.tsx", import.meta.url), "utf8");
  assert.match(control, /Pick<ExmClient\["api"\],\s*"groups"\s*\|\s*"groupAgents"\s*\|\s*"convertGroupType">/);
  const desktopGroup = readFileSync(new URL("./DesktopGroupType.tsx", import.meta.url), "utf8");
  assert.match(desktopGroup, /api:\s*ExmClient\["api"\]/, "The actual desktop caller accepts the nested group API too");
  const api = client().api;
  for (const method of [api.groups, api.groupAgents, api.convertGroupType]) assert.equal(typeof method, "function");
});
