/** 主框架：导航与对象范围；页面随选择切换，已有资源的归属不变。 */
import React, { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { message, Menu, Tag } from "antd";
import {
  ApartmentOutlined,
  BookOutlined,
  ClusterOutlined,
  CloseOutlined,
  DatabaseOutlined,
  FileTextOutlined,
  MenuOutlined,
  MessageOutlined,
  ApiOutlined,
  SettingOutlined,
  UserOutlined,
  FundOutlined,
  ClockCircleOutlined,
  AppstoreAddOutlined,
  DeploymentUnitOutlined,
  CommentOutlined,
  ThunderboltOutlined,
  SafetyCertificateOutlined,
  MenuFoldOutlined,
  MenuUnfoldOutlined,
} from "@ant-design/icons";
import { api } from "./api";
import { canLeaveSettings } from "./settingsNavigation";
import { isTaskSideTitle } from "./session";
import { SubbarSlotContext } from "./components/Subbar";
import { useExm } from "./store";
import { useT, type TKey } from "./i18n/core";
import { ACCENTS, accentColor, THEMES, useTheme, type ThemeKey } from "./theme";
import { CharStream } from "./components/CharStream";
import { CommandPalette } from "./components/CommandPalette";
import { DataStream } from "./components/DataStream";
import { Emblem } from "./components/Emblem";
import { OrbitRings } from "./components/OrbitRings";
import { TelemetryBar } from "./components/TelemetryBar";
import { OperationTargetSelector, OperationTargetMobileButton } from "./components/OperationTargetSelector";
import { openOperationSession, refreshOperationDirectory, useOperationContext, useOperationScope } from "./operationContext";
import { targetKey } from "../../client/src/operationContext";
import { useIsNarrow } from "./useIsNarrow";
import type { FlowPeerLocation } from "./views/FlowsView";
import type { FlowPeerWorkspaceLocation } from "./views/FlowPeerWorkspace";
/* 视图懒加载（React.lazy + 动态 import）：按视图切分 chunk，首屏只拉 shell + 当前视图，
 * 其余视图在导航到时才加载（vendor 三方库另行在 vite.config.ts 的 manualChunks 分组缓存） */
const LoginView = lazy(() => import("./views/LoginView").then((m) => ({ default: m.LoginView })));
const SetupKeyView = lazy(() => import("./views/SetupKeyView").then((m) => ({ default: m.SetupKeyView })));
const ChatView = lazy(() => import("./views/ChatView").then((m) => ({ default: m.ChatView })));
const FlowsView = lazy(() => import("./views/FlowsView").then((m) => ({ default: m.FlowsView })));
const FlowPeerWorkspace = lazy(() => import("./views/FlowPeerWorkspace").then((m) => ({ default: m.FlowPeerWorkspace })));
const TasksView = lazy(() => import("./views/TasksView").then((m) => ({ default: m.TasksView })));
const ModelsView = lazy(() => import("./views/models/ModelsView").then((m) => ({ default: m.ModelsView })));
const GraphView = lazy(() => import("./views/GraphView").then((m) => ({ default: m.GraphView })));
const LedgerView = lazy(() => import("./views/LedgerView").then((m) => ({ default: m.LedgerView })));
const MemoryView = lazy(() => import("./views/MemoryView").then((m) => ({ default: m.MemoryView })));
const KnowledgeView = lazy(() => import("./views/KnowledgeView").then((m) => ({ default: m.KnowledgeView })));
const SettingsView = lazy(() => import("./views/settings/SettingsView").then((m) => ({ default: m.SettingsView })));
const SinglesView = lazy(() => import("./views/SinglesView").then((m) => ({ default: m.SinglesView })));
const SkillsView = lazy(() => import("./views/SkillsView").then((m) => ({ default: m.SkillsView })));
const PluginsView = lazy(() => import("./views/PluginsView").then((m) => ({ default: m.PluginsView })));
const AutomationsView = lazy(() => import("./views/AutomationsView").then((m) => ({ default: m.AutomationsView })));
const ActivityView = lazy(() => import("./views/ActivityView").then((m) => ({ default: m.ActivityView })));
const ApprovalsView = lazy(() => import("./views/ApprovalsView").then((m) => ({ default: m.ApprovalsView })));
/** 智能连结页（nexus-channels-merge）：通道已并入，三页签合一 */
const NexusView = lazy(() => import("./views/channels/ChannelsView").then((m) => ({ default: m.ChannelsView })));

/** 懒加载 chunk 未就绪时的兜底：品牌徽记 + 等宽字状态行（替代裸 Spin） */
function ViewSuspense({ children }: { children: React.ReactNode }): React.ReactElement {
  return (
    <Suspense
      fallback={
        <div className="view-loading">
          <Emblem size={56} charging />
          <span className="view-loading-text">LOADING</span>
        </div>
      }
    >
      {children}
    </Suspense>
  );
}

type ViewKey =
  | "chat"
  | "flows"
  | "tasks"
  | "graph"
  | "agent"
  | "nexus"
  | "skills"
  | "plugins"
  | "models"
  | "automations"
  | "ledger"
  | "memory"
  | "knowledge"
  | "activity"
  | "approvals"
  | "settings";

/** 合法视图键（hash 路由白名单校验） */
const VIEW_KEYS: ViewKey[] = [
  "chat", "flows", "tasks", "agent", "nexus", "graph", "automations",
  "skills", "plugins", "models", "approvals", "ledger", "memory", "knowledge", "activity", "settings",
];

/** 从 hash 解析视图：#/chat/<sessionId> → { view: chat, session }; 非法回落 chat */
function parseHash(): { view: ViewKey; session?: string } {
  const h = location.hash.replace(/^#\/?/, "");
  if (!h) return { view: "chat" };
  const [head, sub] = h.split("/");
  const view = VIEW_KEYS.find((k) => k === head);
  if (!view) return { view: "chat" };
  return { view, session: sub };
}

/** 侧栏清单 */
export const NAV_ITEMS: {
  key: ViewKey;
  en: string;
  labelKey: string;
  icon: React.ReactNode;
  /** 实验性功能标记：侧栏显示「实验」角标 */
  experimental?: boolean;
}[] = [
  { key: "chat", en: "CHAT", labelKey: "nav.chat", icon: <MessageOutlined /> },
  { key: "flows", en: "FLOWS", labelKey: "nav.flows", icon: <CommentOutlined /> },
  { key: "tasks", en: "TASKS", labelKey: "nav.tasks", icon: <ThunderboltOutlined /> },
  { key: "agent", en: "AGENTS", labelKey: "nav.agent", icon: <UserOutlined /> },
  { key: "nexus", en: "NEXUS", labelKey: "nav.nexus", icon: <ClusterOutlined /> },
  { key: "models", en: "MODELS", labelKey: "nav.models", icon: <ApiOutlined /> },
  { key: "plugins", en: "PLUGINS", labelKey: "nav.plugins", icon: <AppstoreAddOutlined /> },
  { key: "graph", en: "DAG", labelKey: "nav.dag", icon: <ApartmentOutlined /> },
  { key: "automations", en: "CRON", labelKey: "nav.cron", icon: <ClockCircleOutlined /> },
  { key: "memory", en: "MEMORY GRAPH", labelKey: "nav.memory", icon: <DatabaseOutlined /> },
  { key: "knowledge", en: "KNOWLEDGE BASE", labelKey: "nav.knowledge", icon: <BookOutlined /> },
  { key: "skills", en: "SKILLS", labelKey: "nav.skills", icon: <DeploymentUnitOutlined /> },
  { key: "approvals", en: "APPROVALS", labelKey: "nav.approvals", icon: <SafetyCertificateOutlined /> },
  { key: "ledger", en: "LEDGER", labelKey: "nav.ledger", icon: <FundOutlined /> },
  { key: "activity", en: "EVENTS", labelKey: "nav.events", icon: <FileTextOutlined /> },
  { key: "settings", en: "CONFIG", labelKey: "nav.settings", icon: <SettingOutlined /> },
];

export default function App(): React.ReactElement {
  const operationTarget = useOperationContext((state) => state.target);
  const operationRevision = useOperationContext((state) => state.revision);
  const operationScope = useOperationScope((scope) => scope);
  const operationScopeReady = !operationScope.loading && !operationScope.error
    && operationScope.key === (operationTarget ? targetKey(operationTarget) : null);
  const config = useExm((s) => s.config);
  const wsConnected = useExm((s) => s.wsConnected);
  const init = useExm((s) => s.init);
  // 聊天未读徽标：通道流未读总数（30s 轮询 + run.finished 事件驱动的刷新链路）
  const [flowUnread, setFlowUnread] = useState(0);
  useEffect(() => {
    let dead = false;
    let sequence = 0;
    setFlowUnread(0);
    if (!operationTarget || !operationScopeReady) return;
    const tick = () => {
      const request = ++sequence;
      void api
        .listChannelFlows()
        .then((fs) => !dead && request === sequence && setFlowUnread(fs.reduce((n, f) => n + (f.unread ?? 0), 0)))
        .catch(() => undefined);
    };
    void tick();
    const h = () => void tick();
    const iv = setInterval(h, 60000);
    window.addEventListener("exm:flows-refresh", h);
    return () => {
      dead = true;
      clearInterval(iv);
      window.removeEventListener("exm:flows-refresh", h);
    };
  }, [operationTarget?.kind, operationTarget?.id, operationScopeReady]);
  const refreshPendingApprovals = useExm((s) => s.refreshPendingApprovals);
  // 审批待办轮询（60s 兜底）：恢复当前会话的内联卡与批量入口，防止 WS 丢事件。
  useEffect(() => {
    void refreshPendingApprovals();
    const h = setInterval(() => void refreshPendingApprovals(), 60000);
    return () => clearInterval(h);
  }, [refreshPendingApprovals]);
  const accent = useTheme((s) => s.accent);
  const setAccent = useTheme((s) => s.setAccent);
  const preset = useTheme((s) => s.preset);
  const setPreset = useTheme((s) => s.setPreset);
  const initial = parseHash();
  const [view, setViewState] = useState<ViewKey>(initial.view);
  const [flowPeer, setFlowPeer] = useState<FlowPeerWorkspaceLocation | null>(null);
  const [flowPeerNavigationError, setFlowPeerNavigationError] = useState("");
  const currentView = useRef(view);
  currentView.current = view;
  const acceptedHash = useRef(location.hash);
  // 同一视图内也可能切换来源深链接。仅在草稿保护通过后切换子路由。
  const [sourceRoute, setSourceRoute] = useState(location.hash);
  const navigationSequence = useRef(0);
  /** 切视图并同步 hash（app-shell-routing）
   *  保留 `#/chat/<sessionId>` 的会话段：此前三元恒为空串，深链进来第一跳就被抹平，
   *  移动端无法判断「是否深链直入会话页」，只能一律落在列表页。 */
  const setView = useCallback((v: ViewKey, confirmed = false) => {
    const seg = location.hash.startsWith("#/chat/") ? location.hash.slice("#/chat/".length) : "";
    const target = "#/" + v + (v === "chat" && seg ? "/" + seg : "");
    const changesSource = (v === "nexus" || v === "plugins") && acceptedHash.current !== target;
    if (!confirmed && (v !== currentView.current || changesSource) && !canLeaveSettings()) return false;
    ++navigationSequence.current;
    setFlowPeer(null);
    setFlowPeerNavigationError("");
    setViewState(v);
    if (location.hash !== target) {
      history.replaceState(null, "", target);
    }
    acceptedHash.current = location.hash;
    setSourceRoute(location.hash);
    return true;
  }, []);
  const openSessionRoute = useCallback(async (id: string, navigate = true) => {
    setFlowPeer(null);
    setFlowPeerNavigationError("");
    const sequence = ++navigationSequence.current;
    const session = await openOperationSession(id);
    if (!session || sequence !== navigationSequence.current) return;
    const destination = session.title.startsWith("channel:") ? "flows" : isTaskSideTitle(session.title) ? "tasks" : "chat";
    if (navigate) setView(destination, true);
    else setViewState(destination);
  }, [setView]);
  const openFlowPeer = useCallback(async (source: FlowPeerLocation & { evidenceSessionId?: string }) => {
    const before = useExm.getState(); const root = before.selectedSession;
    const isOriginal = () => {
      const state = useExm.getState();
      return !state.sessionLoading && state.sessionSelectionRevision === source.selectionRevision && state.sessionId === source.sessionId
        && state.selectedSession === root && root?.id === source.sessionId && root.workspace === source.workspace
        && root.groupType === "peer" && !root.collaborationId && !(root.parentSession && root.parentUpto == null);
    };
    if (currentView.current !== "flows" || !isOriginal() || !source.workspace.trim() || !root) throw new Error("原聊天流范围已变化，请重新打开原任务板。");
    const sequence = ++navigationSequence.current;
    setFlowPeerNavigationError("");
    if (!source.evidenceSessionId) { setFlowPeer({ ...source, groupId: root.groupId }); return; }
    // 明确实例导航不走openSessionRoute，避免channel标题被重新送回Flow或暴露聊天输入。
    const evidence = await api.getSession(source.evidenceSessionId).catch((error: unknown) => {
      // 首次只读失败也属于本次导航；X→Y后迟到的X错误不能借同一原根污染Y。
      if (sequence !== navigationSequence.current || !isOriginal()) return null;
      throw error;
    });
    if (!evidence || sequence !== navigationSequence.current || !isOriginal()) return;
    if (evidence.id !== source.evidenceSessionId || evidence.workspace !== source.workspace || evidence.groupId !== root.groupId
      || evidence.groupType !== "peer" || evidence.parentSession !== source.sessionId || evidence.parentUpto != null || evidence.collaborationId) {
      throw new Error("实例证据回执不属于原根/项目，未打开。");
    }
    // 进入二次选择前保留无输入的原范围壳；失败的选择不能回到普通聊天或丢失恢复入口。
    const original = { sessionId: source.sessionId, workspace: source.workspace, groupId: root.groupId, selectionRevision: source.selectionRevision };
    setFlowPeer(original);
    const selecting = useExm.getState().selectSession(evidence.id, { rootId: source.sessionId, groupId: root.groupId, workspace: source.workspace });
    const revision = useExm.getState().sessionSelectionRevision;
    try {
      await selecting;
      const selected = useExm.getState();
      if (sequence !== navigationSequence.current || selected.sessionSelectionRevision !== revision || selected.sessionId !== evidence.id) return;
      if (selected.selectedSession?.id !== evidence.id || selected.selectedSession.parentSession !== source.sessionId || selected.selectedSession.workspace !== source.workspace
        || selected.selectedSession?.groupId !== root.groupId || selected.selectedSession?.groupType !== "peer"
        || selected.selectedSession?.parentUpto != null || selected.selectedSession?.collaborationId) throw new Error("实例来源在打开时已变化，未绑定旧视图。");
      setFlowPeer({ ...original, evidenceSessionId: evidence.id, selectionRevision: revision });
    } catch (error) {
      if (sequence !== navigationSequence.current || useExm.getState().sessionSelectionRevision !== revision) return;
      setFlowPeerNavigationError(String(error));
    }
  }, []);
  const backToFlow = useCallback(async () => {
    if (!flowPeer || currentView.current !== "flows" || useExm.getState().sessionLoading) return;
    // 这是用户新发起的导航，不要求失效的旧任务票据可用；重新核验固定原根，再建立新选择代际。
    let revision = useExm.getState().sessionSelectionRevision;
    const sequence = ++navigationSequence.current;
    setFlowPeerNavigationError("");
    try {
      const root = await api.getSession(flowPeer.sessionId);
      if (sequence !== navigationSequence.current || useExm.getState().sessionSelectionRevision !== revision) return;
      if (root.id !== flowPeer.sessionId || root.workspace !== flowPeer.workspace || root.groupId !== flowPeer.groupId
        || root.groupType !== "peer" || root.collaborationId || (root.parentSession && root.parentUpto == null)) throw new Error("原根来源已变化，不能改绑返回。");
      const selecting = useExm.getState().selectSession(root.id, { rootId: flowPeer.sessionId, groupId: flowPeer.groupId, workspace: flowPeer.workspace });
      revision = useExm.getState().sessionSelectionRevision;
      await selecting;
      if (sequence !== navigationSequence.current || useExm.getState().sessionSelectionRevision !== revision || useExm.getState().sessionId !== root.id) return;
      const selectedRoot = useExm.getState().selectedSession;
      if (selectedRoot?.id !== flowPeer.sessionId || selectedRoot.workspace !== flowPeer.workspace || selectedRoot.groupId !== flowPeer.groupId
        || selectedRoot.groupType !== "peer" || selectedRoot.collaborationId || (selectedRoot.parentSession && selectedRoot.parentUpto == null)) {
        throw new Error("返回时原根来源已变化，未绑定新范围。");
      }
      setFlowPeer(null);
    } catch (error) {
      if (sequence !== navigationSequence.current || useExm.getState().sessionSelectionRevision !== revision) return;
      setFlowPeerNavigationError(String(error));
    }
  }, [flowPeer]);
  // 二级侧边栏（上下文）：当前 view 有页面侧栏内容才提供入口
  const ctxKind = view === "chat" ? "chat" : view === "flows" ? "flows" : view === "tasks" ? "tasks" : view === "settings" ? "settings" : null;
  const navRequest = useExm((st) => st.navRequest);
  useEffect(() => {
    if (!navRequest) return;
    if (!canLeaveSettings()) { useExm.setState({ navRequest: null }); return; }
    if (navRequest.view === "chat" && navRequest.sessionId) {
      // 路由感知（信息架构 2026-11）：目标会话若不是用户直连会话，落到对应页——
      // 通道流会话 → 「聊天」页；任务会话（job-* / 心跳巡检）→ 「任务」页。
      // 否则对话页左栏（已过滤这两类）看不到跳转目标，呈现「跳了但没到」。
      void openSessionRoute(navRequest.sessionId).catch((error) => message.warning(String(error)));
    } else {
      setView(VIEW_KEYS.find((key) => key === navRequest.view) ?? "chat", true);
    }
    useExm.setState({ navRequest: null });
  }, [navRequest, setView, openSessionRoute]);
  // hashchange：前进/后退导航（hashchange 时不回写 hash，避免回环）
  useEffect(() => {
    const onHash = () => {
      const { view: v, session } = parseHash();
      if (!canLeaveSettings()) { history.replaceState(null, "", acceptedHash.current || "#/chat"); return; }
      ++navigationSequence.current;
      setFlowPeer(null);
      setFlowPeerNavigationError("");
      acceptedHash.current = location.hash;
      setSourceRoute(location.hash);
      setViewState(v);
      if (v === "chat" && session) void openSessionRoute(session, false).catch((error) => message.warning(String(error)));
    };
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, [openSessionRoute]);

  // 键盘跳页（kbd-nav）：G 武装后接页首字母（gc=对话 gf=聊天 gt=任务
  // ga=智能体 gn=智能连结 gd=编排 gm=模型），或 1-9 直达前九项。
  // 输入框/文本域聚焦与修饰键按下时不触发，不干扰正常输入与浏览器快捷键。
  // 映射手选不自动派生：首字母冲突页（graph/automations 等）一律走数字直达。
  useEffect(() => {
    let armed = false;
    const order: ViewKey[] = NAV_ITEMS.map((i) => i.key);
    const goMap: Record<string, ViewKey> = {
      c: "chat",
      f: "flows",
      t: "tasks",
      a: "agent",
      n: "nexus",
      d: "graph",
      m: "models",
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      const el = e.target as HTMLElement | null;
      if (el && (el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.isContentEditable)) return;
      if (e.key === "g" || e.key === "G") {
        armed = true;
        return;
      }
      if (!armed) return;
      armed = false;
      const key = e.key.toLowerCase();
      const dest = /^[1-9]$/.test(key) ? order[Number(key) - 1] : goMap[key];
      if (dest && dest !== view) {
        if (!canLeaveSettings()) return;
        ++navigationSequence.current;
        setFlowPeer(null);
        setFlowPeerNavigationError("");
        setViewState(dest);
        history.replaceState(null, "", "#/" + dest);
        acceptedHash.current = location.hash;
        setSourceRoute(location.hash);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [view]);
  /** 二级侧边栏插槽节点（页面侧栏 portal 目标） */
  const [subbarSlot, setSubbarSlot] = useState<HTMLElement | null>(null);
  /** 底部主题手风琴（预设 + 强调色合并入口）：独立开关 */
  const [themeOpen, setThemeOpen] = useState(false);
  /** 移动端侧栏抽屉（≤860px 时侧栏覆盖呈现） */
  const [navOpen, setNavOpen] = useState(false);
  const [navCollapsed, setNavCollapsed] = useState(false);
  const narrow = useIsNarrow();
  const collapsed = navCollapsed && !narrow;
  const navigationToggle = useRef<HTMLButtonElement>(null);
  const closeNavigation = () => {
    // 让当前键盘事件完整收束并先隐藏抽屉，再将焦点移回开关；在 Enter 的 keydown 内直接聚焦
    // 会把浏览器合成 click 定向到开关，意外再次打开抽屉。
    const restoreFocus = narrow && navOpen;
    setNavOpen(false);
    if (restoreFocus) requestAnimationFrame(() => navigationToggle.current?.focus({ preventScroll: true }));
  };
  // Esc 关闭展开中的面板（输入框聚焦时除外——不干扰会话搜索等本地输入）。
  // 主题面板收起；页面导航已平铺无常开态，右栏独立，不受 Esc 影响。
  useEffect(() => {
    if (!themeOpen) return;
    const onKey = (e: KeyboardEvent) => {
      const el = e.target as HTMLElement | null;
      if (e.key === "Escape" && el?.tagName !== "INPUT" && el?.tagName !== "TEXTAREA") {
        setThemeOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [themeOpen]);
  const t = useT();
  // 登录门：checking = 鉴权中；setup = 首启未设密钥（引导设置）；locked = 未解锁；open = 已进入
  const [gate, setGate] = useState<"checking" | "setup" | "locked" | "open">("checking");
  /** 通道就绪 = 全局端点已配置密钥（apiKey 由服务端掩码回显，非空即已配置） */
  const llmReady = !!config?.llm?.apiKey;
  const initializeConsole = useCallback(async () => {
    await init();
    await refreshOperationDirectory();
    const { view, session } = parseHash();
    if (view === "chat" && session) await openSessionRoute(session, false).catch((error) => message.warning(String(error)));
  }, [init, openSessionRoute]);

  useEffect(() => {
    void (async () => {
      try {
        // 首启引导（部署后首次启动）：未配置访问密钥且未「跳过 / 关闭」提醒 → 设置密钥页
        const st = await api.authStatus();
        if (!st.keyConfigured && !st.setupSnoozed && !st.setupDismissed) {
          setGate("setup");
          return;
        }
        const key = localStorage.getItem("exm.key") ?? "";
        const r = st.keyConfigured ? await api.verifyAuth(key) : { ok: true };
        setGate(r.ok ? "open" : "locked");
        if (r.ok) {
          await initializeConsole();
        }
      } catch {
        setGate("locked");
      }
    })();
  }, [initializeConsole]);

  if (gate === "checking") {
    return (
      <div className="login-wrap">
        <OrbitRings />
        <DataStream side="left" />
        <DataStream side="right" />
        <div className="login-core">
          <div className="login-figure">
            <Emblem size={92} charging />
          </div>
          <span className="brand-name login-brand">EX·MACHINA</span>
          <div className="title-rule" style={{ marginTop: 12 }} />
          <div className="login-sub" style={{ textAlign: "center" }}>
            {t("status.connecting")} <span className="mono">[CONNECTING]</span>
          </div>
        </div>
      </div>
    );
  }
  if (gate === "setup") {
    return (
      <ViewSuspense>
        <SetupKeyView
          onEnter={() => {
            setGate("open");
            void initializeConsole();
          }}
        />
      </ViewSuspense>
    );
  }
  if (gate === "locked") {
    return (
      <ViewSuspense>
        <LoginView
          onUnlock={() => {
            setGate("open");
            void initializeConsole();
          }}
        />
      </ViewSuspense>
    );
  }

  return (
    <SubbarSlotContext.Provider value={subbarSlot}>
      <div className="app-shell" data-view={view} data-nav-collapsed={collapsed}>
      <header className="mobile-appbar">
      <button ref={navigationToggle} className="mobile-nav-btn" onClick={() => setNavOpen(!navOpen)} aria-label="menu" aria-expanded={navOpen} aria-controls="app-navigation">
        {navOpen ? <CloseOutlined /> : <MenuOutlined />}
      </button>
      <span>{t(NAV_ITEMS.find((item) => item.key === view)!.labelKey)}</span>
      <OperationTargetMobileButton openNavigation={() => setNavOpen(true)} />
      <span className="mobile-appbar-brand">EX·MACHINA</span>
      </header>
      {navOpen && <div className="nav-mask" onClick={closeNavigation} />}
      <aside id="app-navigation" className={`app-sider ${navOpen ? "open" : ""} ${collapsed ? "collapsed" : ""} top-open`}
        inert={narrow && !navOpen} aria-hidden={narrow && !navOpen}
        onKeyDown={(event) => { if (event.key === "Escape" && !event.defaultPrevented && narrow && navOpen) {
          event.preventDefault(); closeNavigation();
        } }}>
        {/* 字符流放在侧栏背景里（见 styles.css 的层级说明） */}
        <CharStream />
        {/* 品牌行下方切换浏览范围，不改服务器激活态或资源归属。 */}
        <div className="brand">
          <div className="brand-row">
            <span className="brand-led" />
            <span className="brand-name">EX·MACHINA</span>
          </div>
        </div>
        <button type="button" className="sider-collapse-btn" aria-label={t(collapsed ? "nav.expand" : "nav.collapse")}
          title={t(collapsed ? "nav.expand" : "nav.collapse")} aria-expanded={!collapsed} aria-controls="app-navigation"
          onClick={() => setNavCollapsed((value) => !value)}>
          {collapsed ? <MenuUnfoldOutlined /> : <MenuFoldOutlined />}<span>{t(collapsed ? "nav.expand" : "nav.collapse")}</span>
        </button>
        <OperationTargetSelector />

        {/* ── 页面导航：全量平铺（NAV_ITEMS 全量入口 + 角标；与原菜单同款行）──
            标题头已删（2026-11：平铺形态下「页面」标题无信息量，被指留着干嘛） */}
        <div className="theme-switcher acc-nav open">
          <div className="theme-panel">
            <Menu
              mode="inline"
              inlineCollapsed={collapsed}
              selectedKeys={[view]}
              className="nav-menu"
              items={NAV_ITEMS.map((it) => ({
                key: it.key,
                title: t(it.labelKey),
                "aria-label": t(it.labelKey),
                "data-view-key": it.key,
                icon: it.icon,
                label: (
                  <>
                    <span className="nav-label">{t(it.labelKey)}</span>{t(it.labelKey).toUpperCase() !== it.en && <span className="label-en"> [{it.en}]</span>}
                    {it.key === "flows" && flowUnread > 0 && (
                      <span className="nav-badge" title={`${flowUnread}`}>{flowUnread > 99 ? "99+" : flowUnread}</span>
                    )}
                  </>
                ),
              }))}
              onKeyDown={(event) => { if (event.key === "Enter") event.preventDefault(); }}
              onClick={({ key }) => {
                if (setView(key as ViewKey)) closeNavigation();
              }}
            />
          </div>
        </div>

        {/* ── 二级侧边栏已彻底迁至主内容右栏（subbar-rail，常驻）：
            左主侧栏不再保留入口与面板（2026-11 二次调整）── */}

        {/* 弹性占位：主题压到底 */}
        <div className="sider-grow" />

        {/* ── 底部手风琴：主题（预设 + 强调色合并为单一入口，独立开关）──
            分隔线已删（2026-11：菜单平铺后与主题区无缝衔接，分割线纯占位） */}
        <div className={`theme-switcher theme-merged ${themeOpen ? "open" : ""}`}>
          <button className="theme-toggle" onClick={() => setThemeOpen(!themeOpen)} aria-expanded={themeOpen}>
            <span className="theme-label">{t("theme.label")}</span>
            <span className="theme-current" style={{ color: accentColor(preset, accent) }}>
              {t(`theme.preset.${preset}` as TKey)} · {t(`theme.accent.${accent}` as TKey)}
            </span>
            <span className={`theme-caret ${themeOpen ? "up" : ""}`}>▸</span>
          </button>
          <div className="theme-panel">
            <div className="theme-block">
              <div className="theme-block-label">{t("theme.presetTitle")}</div>
              {THEMES.map((th) => (
                <button
                  key={th.key}
                  className={`theme-option ${preset === th.key ? "active" : ""}`}
                  onClick={() => setPreset(th.key as ThemeKey)}
                >
                  <span className="theme-swatch" style={{ background: th.mode === "light" ? "#ffffff" : "#101218" }} />
                  <span>{t(`theme.preset.${th.key}` as TKey)}</span>
                  <span className="label-en">[{th.key.toUpperCase()}]</span>
                </button>
              ))}
            </div>
            <div className="theme-block">
              <div className="theme-block-label">{t("theme.accentTitle")}</div>
              {ACCENTS.map((a) => (
                <button
                  key={a.key}
                  className={`theme-option ${accent === a.key ? "active" : ""}`}
                  onClick={() => setAccent(a.key)}
                >
                  <span className="theme-swatch" style={{ background: accentColor(preset, a.key) }} />
                  <span>{t(`theme.accent.${a.key}` as TKey)}</span>
                  <span className="label-en">[{a.key.toUpperCase()}]</span>
                </button>
              ))}
            </div>
          </div>
        </div>

        <div className="nav-footer" title={collapsed ? `${wsConnected ? t("status.connected") : t("status.reconnecting")} · ${llmReady ? t("status.link") : t("status.unlinked")}` : undefined}>
          <span className={`status-led ${wsConnected ? "ok" : "bad"}`} />
          <span className="status-text">{wsConnected ? t("status.connected") : t("status.reconnecting")}</span>
          {/* 通道状态：是否已配置模型端点。未配置即无法推理，提示去「模型设置」页补齐。 */}
          <Tag color={llmReady ? "success" : "warning"} className="brand-tag">
            {llmReady ? t("status.link") : t("status.unlinked")}
          </Tag>
        </div>
      </aside>
      <main className="app-content">
        <ViewSuspense>
          {/* 只在路由切换时重挂载；默认对象变化不能销毁资源页或草稿。 */}
          <div className="view-stage" key={view}>
            {view === "chat" && <ChatView />}
            {view === "flows" && (flowPeer ? <FlowPeerWorkspace key={`${flowPeer.sessionId}:${flowPeer.evidenceSessionId ?? "root"}:${flowPeer.selectionRevision}`}
              location={flowPeer} navigationFailure={flowPeerNavigationError} onBack={backToFlow} onEvidence={openFlowPeer} /> : <FlowsView onManagePeer={openFlowPeer} onOpenPeerEvidence={openFlowPeer} />)}
            {view === "tasks" && <TasksView />}
            {view === "graph" && <GraphView />}
            {view === "automations" && <AutomationsView />}
            {view === "memory" && <MemoryView />}
            {view === "approvals" && <ApprovalsView />}
            {view === "agent" && <SinglesView />}
            {view === "nexus" && <NexusView key={sourceRoute} openDirectory={sourceRoute === "#/nexus/directory"} />}
            {view === "skills" && <SkillsView />}
            {view === "plugins" && <PluginsView key={sourceRoute} sourceRoute={sourceRoute} />}
            {view === "models" && <ModelsView />}
            {view === "ledger" && <LedgerView />}
            {view === "knowledge" && <KnowledgeView />}
            {view === "activity" && <ActivityView />}
            {view === "settings" && <SettingsView />}
          </div>
        </ViewSuspense>
      </main>
      {/* ── 二级侧边栏（右栏，常驻）：页面自己的侧栏内容（会话/聊天流/任务会话/
          设置分类导航）portal 到这里。独立于左主侧栏，无开关——进页即现。── */}
      {ctxKind && (
        <aside className={`subbar-rail subbar-rail-${ctxKind}`}>
          <div className="sider-subpanel" ref={setSubbarSlot} />
        </aside>
      )}
      {/* Telemetry occupies its own grid row, never overlays content. */}
      <TelemetryBar />
      {/* 全局会话速查（Ctrl/Cmd+K）：Modal 自带 portal，挂根部即可 */}
      <CommandPalette scopeKey={operationTarget ? targetKey(operationTarget) : null} scopeRevision={operationRevision}
        ready={operationScopeReady} loading={operationScope.loading} error={operationScope.error} pages={NAV_ITEMS}
        onNavigate={(key) => { const item = NAV_ITEMS.find((item) => item.key === key); return Boolean(item && setView(item.key)); }} />
      </div>
    </SubbarSlotContext.Provider>
  );
}
