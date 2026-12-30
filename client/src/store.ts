/** 全局状态（Zustand）+ WS 事件处理 */
import { create } from "zustand";
import { message } from "antd";
import type {
  AgentDefinition,
  ApprovalItem,
  ArtifactItem,
  ChatMessage,
  Session,
  SessionLedger,
  Statement,
  TaskGraph,
  TerminalJobSnapshot,
  ToolCallItem,
  RunProgress,
} from "./types";
import type { ApprovalRequest, ContextSource, ContextSourceGap, GatewayConfig, GroupMeta, PlanAppliedItem, PlanInfo, QueuedTaskItem, RecallHit, SpawnBgItem, TodoItem, WorkflowRelation } from "./api";
import type { ExmClient } from "./api/client";
import type { Translate } from "./translate";
import type { PeerStartOptions } from "./api/peer";
import { PENDING_APPROVAL_SNAPSHOT_LIMIT } from "./api/approvals";
import { latestSuperHalt, superHaltFromPayload, type SuperHalt } from "./superAgent";

export interface TimelineItem {
  kind: "dispatch" | "sync" | "arbitration" | "memory" | "error" | "cron" | "budget" | "model";
  agentId?: string;
  nodeId?: string;
  /** 派发对应的子会话（可点击跳转查看子个体过程流） */
  childSessionId?: string;
  text: string;
}

/** 子个体实时过程流的一段（思考 / 正文 / 工具，按事件到达顺序交错） */
export interface LivePart {
  kind: "thinking" | "text" | "tool";
  text?: string;
  callId?: string;
}

export interface WsEvent {
  type: string;
  sessionId: string;
  payload: unknown;
}

/** 只描述已绑定会话的历史读取；实时消息不冒充成功的持久快照，空快照也有 hasData。 */
export interface SessionHistoryState {
  sessionId: string | null;
  selectionRevision: number;
  requestRevision: number;
  loading: boolean;
  hasData: boolean;
  error: string | null;
}

export interface ExmState {
  sessions: Session[];
  /** 未读计数（会话 id → 条数；切走后该会话的新末条计入） */
  unreadCounts: Record<string, number>;
  sessionId: string | null;
  selectedSession: Session | null;
  sessionLoading: boolean;
  sessionError: string | null;
  /** Explicit selection generation, including requests that have not completed. */
  sessionSelectionRevision: number;
  messages: ChatMessage[];
  sessionHistory: SessionHistoryState;
  graph: TaskGraph | null;
  agents: AgentDefinition[];
  ledger: SessionLedger | null;
  config: GatewayConfig | null;
  running: boolean;
  wsConnected: boolean;
  /** WS仅使当前会话任务板失效，不广播实例私有轨迹。 */
  peerVersion: number;
  contextPruningVersion: number;
  instructionMemoryVersion: number;
  deviceVersion: number;
  /** 仅用于核对本次确认的失效通知，不保存活动正文或赋予动作权限。 */
  deviceConfirmation?: { session: string; device: string; request: string };
  mediaVersion: number;
  liveOrch: string;
  /** 指挥体思维链（分轨流式，不与回答混流） */
  liveThinking: string;
  /** 子个体实时过程流：思考/工具/输出按发生顺序交错（子会话实时视图数据源） */
  liveParts: Record<string, LivePart[]>;
  /** 当前轮工具执行轨迹（编程软件式过程透明；run.finished 后并入最终消息） */
  runToolCalls: ToolCallItem[];
  /** Core-provided run status; never inferred from model output. */
  runProgress: RunProgress | null;
  /** Output classification only; never task acceptance. */
  superHalt: SuperHalt | null;
  /** Session/workspace-scoped background terminal processes. */
  terminalJobs: TerminalJobSnapshot[];
  /** Apply the session-detail activity and terminal-job snapshot without side effects. */
  applyActivitySnapshot: (sessionId: string, events?: WsEvent[], terminalJobs?: TerminalJobSnapshot[], running?: boolean) => void;
  /** 待人工审批单（聊天内联裁决） */
  approvals: ApprovalItem[];
  /** 计划模式（spec plan-mode WebUI 卡片）：当前会话计划数据 + 拉取防抖 */
  plan: PlanInfo | null;
  planSession: string | null;
  planApplied: PlanAppliedItem[] | null;
  planPending: boolean;
  planDirtyAt: number;
  refreshPlan: (sessionId: string) => Promise<void>;
  decidePlan: (action: "approve" | "reject" | "setMode", plan?: boolean) => Promise<void>;
  /** 会话工作流关联视图（capability-parity 4.6）：goal/spec/plan 三层只读徽标条
   *  数据源——关系是派生视图，事实仍在 workflow.* 事件；写操作走 CLI/聊天命令。 */
  workflow: WorkflowRelation | null;
  refreshWorkflow: (sessionId: string) => Promise<void>;
  /** 上下文来源（capability-parity 6.3）：文件/记忆/检索/技能的清单——状态、禁用位与
   *  缺失原因。前端不自算任何状态：清单每次整表向 Core 取（GET /sessions/:id/context），
   *  停用/恢复/刷新打 Core 的同一治理接口——通道 /context 与 CLI exm context 共用同一事实源。
   *  null = 尚未成功取到（会话不存在、项目会话未经项目连接等）：界面显示「暂不可用」，
   *  不伪造空清单（空清单会被读成「没有来源」）。 */
  contextSources: ContextSource[] | null;
  /** 整层缺席的文件来源及原因（Core 给出的事实；未绑定项目 → 没有项目层）。
   *  与 contextSources 同生同灭：清单取到时一并更新，取不到时保持原值。 */
  contextGaps: ContextSourceGap[];
  refreshContextSources: (sessionId: string) => Promise<void>;
  /** 停用/恢复某来源的**自动注入**；清单以 Core 回传为准（不做乐观更新） */
  setContextSource: (sessionId: string, key: string, disabled: boolean) => Promise<void>;
  /** 单来源刷新。失败不抛（Core 用 200 + ok=false 回报）；返回是否成功与 Core 给的失败原因 */
  refreshContextSource: (sessionId: string, key: string) => Promise<{ ok: boolean; error: string }>;
  /** 任务清单（spec agent-todo）：todo.updated 事件快照 */
  todo: { count: number; doneCount: number; allDone: boolean; items: TodoItem[] } | null;
  /** 后台子任务卡（spec subagent-spawn WebUI 呈现）：spawn.started/finished 事件维护 */
  spawns: SpawnBgItem[];
  /** 任务队列（task-queue）：task_queue.updated 事件快照（切会话/刷新后回放恢复） */
  taskQueue: { running: number; queued: number; items: QueuedTaskItem[] } | null;
  /** 清除全部后台子任务卡（终态收讫后手动清理） */
  clearSpawns: () => void;
  timeline: TimelineItem[];
  /** 时间线归属会话：切到子会话/其它会话时不在那里展示别处的调度轨迹 */
  timelineSession: string | null;
  lastRecall: RecallHit[];
  memoryVersion: number;
  groups: GroupMeta[];
  activeGroup: string;

  init: () => Promise<void>;
  loadGroups: () => Promise<void>;
  switchGroup: (id: string) => Promise<void>;
  setTarget: (mode: "group" | "single", id?: string) => Promise<void>;
  createGroup: (body: { name: string; id?: string; description?: string }) => Promise<void>;
  refreshAgents: () => Promise<void>;
  selectSession: (id: string, peerScope?: { rootId: string; groupId: string; workspace: string }) => Promise<void>;
  /** Detach this client's selection and subscription, without stopping the server-side run. */
  clearSession: () => void;
  /** Refresh selected-session history only; stale responses cannot replace newer live events. */
  refreshSessionMessages: (id: string) => Promise<void>;
  newSession: (target?: string) => Promise<void>;
  send: (text: string, images?: string[], mode?: string | null, agent?: string, peer?: PeerStartOptions) => Promise<boolean>;
  /** 会话列表已完成首次加载（骨架屏判定） */
  sessionsLoaded: boolean;
  /** 会话输入草稿（内存态；sessionStorage 镜像持久化） */
  drafts: Record<string, string>;
  setDraft: (sessionId: string, text: string) => void;
  /** 全局待审批数（侧栏角标数据源；轮询兜底——WS 丢事件时也能恢复） */
  pendingApprovals: number;
  refreshPendingApprovals: () => Promise<void>;
  /** 新消息落会话列表时刷新该会话的末条预览（chat-ergonomics） */
  updateSessionPreview: (sessionId: string, preview: string) => void;
  /** 会话置顶切换（乐观更新 + 服务端落库） */
  toggleSessionPin: (sessionId: string, pinned: boolean) => Promise<void>;
  /** 清会话未读（进入会话时） */
  clearUnread: (sessionId: string) => void;
  /** 全部已读（清 unreadCounts 全表） */
  markAllRead: () => void;
  saveConfig: (body: Record<string, unknown>) => Promise<void>;
  decideApproval: (id: string, approve: boolean, scope?: "once" | "session" | "allowlist") => Promise<ApprovalRequest | null>;
  handleEvent: (evt: WsEvent) => void;
  setWs: (ok: boolean) => void;
  bumpMemory: () => void;
  /** 跨视图导航请求（审批→会话跳转等）：App 订阅消费 */
  navRequest: { view: string; sessionId?: string; messageId?: string; nonce: number } | null;
  /** 消息定位请求（检索命中）：ChatView 加载消息后滚动并短暂高亮，消费即清空 */
  focusMessage: { sessionId: string; messageId: string; nonce: number } | null;
  requestNav: (view: string, sessionId?: string, messageId?: string) => void;
  markSessionsLoaded: () => void;
}

/** 会话输入草稿（chat-ergonomics）：内存 + sessionStorage 双写；发送成功即清除 */
const draftKey = (id: string) => `exm.draft.${id}`;
const scopedDraftKey = (scope: string) => scope === "default" ? "exm.drafts" : `exm.drafts.${scope}`;

function loadDrafts(scope: string): Record<string, string> {
  try {
    const key = scopedDraftKey(scope);
    const raw = sessionStorage.getItem(key);
    return raw ? JSON.parse(raw) as Record<string, string> : {};
  } catch {
    return {};
  }
}

/** 实时过程流追加：同类（思考/正文）并入末段，避免逐字成条 */
function appendPart(map: Record<string, LivePart[]>, agent: string, part: LivePart): Record<string, LivePart[]> {
  const list = [...(map[agent] ?? [])];
  const last = list[list.length - 1];
  if (last && last.kind === part.kind && (part.kind === "thinking" || part.kind === "text")) {
    list[list.length - 1] = { ...last, text: (last.text ?? "") + (part.text ?? "") };
  } else {
    list.push(part);
  }
  return { ...map, [agent]: list };
}

function terminalSnapshot(value: unknown): TerminalJobSnapshot | null {
  if (!value || typeof value !== "object") return null;
  const job = value as Partial<TerminalJobSnapshot>;
  const statuses: TerminalJobSnapshot["status"][] = ["running", "exited", "cancelled", "timedOut", "failed", "interrupted"];
  if (typeof job.taskId !== "string" || !job.taskId || !statuses.includes(job.status as TerminalJobSnapshot["status"])) return null;
  return {
    taskId: job.taskId,
    command: String(job.command ?? ""),
    status: job.status as TerminalJobSnapshot["status"],
    startedAtMs: Number(job.startedAtMs ?? 0),
    ...(typeof job.finishedAtMs === "number" ? { finishedAtMs: job.finishedAtMs } : {}),
    ...(typeof job.exitCode === "number" ? { exitCode: job.exitCode } : {}),
    outputPreview: String(job.outputPreview ?? ""),
    outputBytes: Number(job.outputBytes ?? 0),
    outputTruncated: Boolean(job.outputTruncated),
    ...(typeof job.error === "string" ? { error: job.error } : {}),
  };
}

function orderTerminalJobs(jobs: TerminalJobSnapshot[]): TerminalJobSnapshot[] {
  return [...jobs].sort((a, b) => b.startedAtMs - a.startedAtMs).slice(0, 32);
}

/** 会话列表默认选中：跳过子会话（自动落到最近的主会话） */
function firstMainSession(list: Session[]): Session | undefined {
  return list.find((s) => !s.title.startsWith("sub:")) ?? list[0];
}

type StoreApi = Pick<ExmClient["api"], "listSessions" | "agents" | "getConfig" | "groups" | "setTarget" | "switchGroup" | "createGroup"
  | "getSession" | "graph" | "messages" | "sessionEvents" | "createSession" | "chat" | "putConfig" | "decideApproval"
  | "getPlan" | "decidePlan" | "listApprovals" | "pinSession" | "sessionTokens" | "sessionArchive" | "listArchivedSessions"
  | "listAllSessions" | "batchSessions" | "renameSession" | "deleteSession" | "searchSessions" | "stopSession"
  | "forkSession" | "editSession" | "sessionSnapshots" | "evidence" | "sessionEvents" | "decidePlan" | "createGroup"
  | "setGroupModel" | "setAgentModel" | "groupAgents" | "listSingles" | "getTarget" | "llmProfiles" | "decidePlan" | "getWorkflow"
  | "getContextSources" | "decideContextSource">;

interface Lifecycle {
  ws: WebSocket | null;
  wsGen: number;
  selectSeq: number;
  stateRevision: number;
  historyRequest: number;
  finishedAgents: Set<string>;
  approvalRevision: number;
  approvalRequest: number;
  localMessageSeq: number;
  wsBackoff: number;
  wsLastFrame: number;
  wsWatch: ReturnType<typeof setInterval> | null;
  wsHeartbeat: ReturnType<typeof setInterval> | null;
  wsRetry: ReturnType<typeof setTimeout> | null;
  replayingActivity: boolean;
  /** 仅当前轮尚未被终态消费的即时 halt；历史恢复只写展示态，不填此凭证。 */
  pendingSuperHalt: SuperHalt | null;
}

function socketRuntime(life: Lifecycle, api: StoreApi, serverBase: () => string, accessKey: () => string,
  state: () => ExmState, update: (patch: Partial<ExmState>) => void, disposed: () => boolean,
  checkSession: (session: Session, id: string) => void) {
  const connect = () => {
    const sessionId = state().sessionId;
    if (!sessionId || disposed()) return;
    const gen = ++life.wsGen;
    ++life.historyRequest;
    if (state().sessionHistory.sessionId === sessionId) update({ sessionHistory: { ...state().sessionHistory,
      selectionRevision: life.selectSeq, requestRevision: life.historyRequest, loading: false } });
    if (life.wsRetry !== null) { clearTimeout(life.wsRetry); life.wsRetry = null; }
    if (life.wsHeartbeat !== null) { clearInterval(life.wsHeartbeat); life.wsHeartbeat = null; }
    life.ws?.close();
    state().setWs(false);
    const base = serverBase();
    const proto = base.startsWith("https") || (!base && location.protocol === "https:") ? "wss" : "ws";
    const host = base ? base.replace(/^https?:\/\//, "") : location.host;
    const workspace = state().selectedSession?.workspace;
    const scoped = workspace ? `&workspace=${encodeURIComponent(workspace)}` : "";
    const socket = new WebSocket(`${proto}://${host}/ws?sessionId=${encodeURIComponent(sessionId)}${scoped}&key=${encodeURIComponent(accessKey())}`);
    life.ws = socket;
    life.wsLastFrame = Date.now();
    socket.onopen = () => {
      if (gen !== life.wsGen || disposed()) return;
      life.wsBackoff = 0;
      life.wsLastFrame = Date.now();
      state().setWs(true);
      void state().refreshPendingApprovals();
      const sequence = life.selectSeq;
      const revision = life.stateRevision;
      // 历史与元数据独立读取；图/会话详情失败不能屏蔽历史或伪装成历史失败。
      void state().refreshSessionMessages(sessionId);
      void Promise.all([api.graph(sessionId), api.getSession(sessionId)]).then(([graph, session]) => {
        if (gen !== life.wsGen || state().sessionId !== sessionId || life.selectSeq !== sequence || life.stateRevision !== revision) return;
        checkSession(session, sessionId);
        const running = session.running ?? (graph.nodes ?? []).some((node) => ["running", "dispatched", "syncing", "arbitrating"].includes(String(node.status ?? "")));
        state().setWs(true);
        update({ graph: graph.nodes?.length ? graph : null, running, ledger: session.ledger });
        state().applyActivitySnapshot(sessionId, session.activity?.events, session.terminalJobs, running);
      }).catch(() => { /* 元数据失败不改历史读取状态，也不清现有消息/活动。 */ });
    };
    socket.onclose = () => {
      if (gen !== life.wsGen) return;
      if (life.wsHeartbeat !== null) { clearInterval(life.wsHeartbeat); life.wsHeartbeat = null; }
      state().setWs(false);
      const delay = [2000, 5000, 10000, 30000][Math.min(life.wsBackoff++, 3)];
      life.wsRetry = setTimeout(() => { life.wsRetry = null; if (gen === life.wsGen && state().sessionId === sessionId) connect(); }, delay);
    };
    socket.onmessage = (message) => {
      if (gen !== life.wsGen) return;
      life.wsLastFrame = Date.now();
      if (message.data === "pong") return;
      try { state().handleEvent(JSON.parse(String(message.data)) as WsEvent); } catch { /* ignore malformed frames */ }
    };
    life.wsHeartbeat = setInterval(() => {
      if (socket.readyState === WebSocket.OPEN) { try { socket.send("ping"); } catch { /* watchdog reconnects */ } }
    }, 20_000);
    if (life.wsWatch === null) life.wsWatch = setInterval(() => {
      const current = life.ws;
      if (current && (current.readyState === WebSocket.OPEN || current.readyState === WebSocket.CONNECTING)
        && Date.now() - life.wsLastFrame > 45_000) connect();
    }, 10_000);
  };
  const reconnect = () => {
    if (life.ws?.readyState === WebSocket.OPEN && Date.now() - life.wsLastFrame <= 45_000) return;
    life.wsBackoff = 0; connect();
  };
  const visible = () => { if (document.visibilityState === "visible") reconnect(); };
  window.addEventListener("online", reconnect);
  document.addEventListener("visibilitychange", visible);
  return {
    connect,
    reconnect: connect,
    disconnect: () => {
      ++life.wsGen;
      if (life.wsRetry !== null) { clearTimeout(life.wsRetry); life.wsRetry = null; }
      if (life.wsHeartbeat !== null) { clearInterval(life.wsHeartbeat); life.wsHeartbeat = null; }
      life.ws?.close(); life.ws = null;
      state().setWs(false);
    },
    dispose: () => {
      ++life.wsGen;
      if (life.wsRetry !== null) clearTimeout(life.wsRetry);
      if (life.wsHeartbeat !== null) clearInterval(life.wsHeartbeat);
      if (life.wsWatch !== null) clearInterval(life.wsWatch);
      life.ws?.close(); life.ws = null;
      window.removeEventListener("online", reconnect);
      document.removeEventListener("visibilitychange", visible);
    },
  };
}

export function createExmStore(options: Pick<ExmClient, "serverBase" | "accessKey"> & {
  api: StoreApi;
  tr: Translate;
  project?: { id: string; workspace: string };
  autoCreateSession?: boolean;
  initializeSessions?: boolean;
  sessionTarget?: () => string | null | undefined;
  sessionTargetRevision?: () => number;
  onEvent?: (event: WsEvent, state: ExmState) => void;
}) {
const { api, serverBase, accessKey, tr, project } = options;
const draftScope = project?.id ?? "default";
// 资源访问由服务端权限和项目边界约束；新操作默认值不是已有会话的归属边界。
const belongs = (session: Session) => !project || session.workspace === project.workspace;
let disposed = false;

const lifecycle: Lifecycle = { ws: null, wsGen: 0, selectSeq: 0, stateRevision: 0, historyRequest: 0, finishedAgents: new Set(), approvalRevision: 0, approvalRequest: 0,
  localMessageSeq: 0, wsBackoff: 0, wsLastFrame: 0, wsWatch: null, wsHeartbeat: null, wsRetry: null, replayingActivity: false, pendingSuperHalt: null };

const consumeSuperHalt = (sessionId: string, payload: unknown, legacyFinish = false): SuperHalt | null => {
  const previous = lifecycle.pendingSuperHalt;
  lifecycle.pendingSuperHalt = null;
  const value = payload && typeof payload === "object" && !Array.isArray(payload) ? payload as Record<string, unknown> : null;
  if (legacyFinish && value && !("haltKind" in value) && (value.sessionId === undefined || value.sessionId === sessionId)) {
    return previous?.sessionId === sessionId ? previous : null;
  }
  return superHaltFromPayload(sessionId, payload, previous);
};

function checkSession(session: Session, id: string) {
  if (!session || session.id !== id) throw new Error("网关返回的会话标识与请求不一致");
  if (!belongs(session)) throw new Error("该会话不属于当前项目");
}

function emptyHistory(sessionId: string | null): SessionHistoryState {
  return { sessionId, selectionRevision: lifecycle.selectSeq, requestRevision: lifecycle.historyRequest,
    loading: false, hasData: false, error: null };
}

/** 所有历史回填共用同一守卫；只读，不重选/重连，不清草稿、运行或实时段。 */
async function refreshHistory(id: string): Promise<void> {
  if (disposed || useExm.getState().sessionId !== id) return;
  const sequence = lifecycle.selectSeq;
  const request = ++lifecycle.historyRequest;
  const revision = lifecycle.stateRevision;
  const base = serverBase();
  const current = () => !disposed && serverBase() === base && useExm.getState().sessionId === id
    && lifecycle.selectSeq === sequence && lifecycle.historyRequest === request;
  const previous = useExm.getState().sessionHistory;
  const history: SessionHistoryState = { ...(previous.sessionId === id ? previous : emptyHistory(id)),
    selectionRevision: sequence, requestRevision: request, loading: true };
  useExm.setState({ sessionHistory: history });
  try {
    const messages = await api.messages(id);
    // 既有 wire 契约要求每行 sessionId；不猜测缺字段或继承材料的消息归属。
    if (!Array.isArray(messages) || messages.some((item) => !item || item.sessionId !== id)) {
      throw new Error("网关返回的历史消息不属于请求会话，未应用快照");
    }
    if (!current()) return;
    if (revision !== lifecycle.stateRevision) {
      // 成功但已过时的快照不能抹掉新 WS/本地消息，也不算已恢复历史读取。
      useExm.setState({ sessionHistory: { ...history, loading: false } });
      return;
    }
    useExm.setState((state) => {
      const parts = { ...state.liveParts };
      for (const agent of lifecycle.finishedAgents) delete parts[agent];
      const completed = lifecycle.finishedAgents.size > 0;
      lifecycle.finishedAgents.clear();
      return { messages, ...(completed ? { liveParts: parts } : {}),
        sessionHistory: { ...history, loading: false, hasData: true, error: null } };
    });
  } catch (error) {
    if (current()) useExm.setState({ sessionHistory: { ...history, loading: false, error: String(error) } });
  }
}

async function createSession(target?: string) {
  const selection = lifecycle.selectSeq;
  const session = await api.createSession(tr("session.new"), target ? { target } : undefined);
  if (disposed || selection !== lifecycle.selectSeq) return;
  if (!belongs(session)) throw new Error("网关没有将新会话绑定到当前项目");
  if (target && session.groupId !== target) throw new Error("网关返回的新会话归属与请求对象不一致");
  useExm.setState((state) => ({ sessions: [session, ...state.sessions] }));
  if (selection === lifecycle.selectSeq) await useExm.getState().selectSession(session.id);
}

const useExm = create<ExmState>((set, get) => ({
  sessions: [],
  unreadCounts: {},
  sessionsLoaded: false,
  sessionId: null,
  selectedSession: null,
  sessionLoading: false,
  sessionError: null,
  sessionSelectionRevision: 0,
  messages: [],
  sessionHistory: emptyHistory(null),
  graph: null,
  agents: [],
  ledger: null,
  config: null,
  running: false,
  wsConnected: false,
  peerVersion: 0,
  contextPruningVersion: 0,
  instructionMemoryVersion: 0,
  deviceVersion: 0,
  mediaVersion: 0,
  liveOrch: "",
  liveThinking: "",
  liveParts: {},
  runToolCalls: [],
  runProgress: null,
  superHalt: null,
  terminalJobs: [],
  approvals: [],
  plan: null,
  planSession: null,
  planApplied: null,
  planPending: false,
  planDirtyAt: 0,
  workflow: null,
  contextSources: null,
  contextGaps: [],
  todo: null,
  spawns: [],
  taskQueue: null,
  timeline: [],
  timelineSession: null,
  lastRecall: [],
  memoryVersion: 0,
  groups: [],
  activeGroup: "default",

  init: async () => {
    if (options.initializeSessions === false) {
      const config = await api.getConfig();
      if (disposed) return;
      set({ config });
      await get().loadGroups();
      get().markSessionsLoaded();
      return;
    }
    const [sessions, agents, config] = await Promise.all([
      api.listSessions(),
      api.agents(),
      project ? null : api.getConfig(),
    ]);
    if (disposed) return;
    if (!sessions.every(belongs)) throw new Error("网关返回了其他项目的会话，请检查网关版本");
    set({ sessions, agents, config });
    get().markSessionsLoaded();
    await get().loadGroups();
    const preferred = project ? sessionStorage.getItem(`exm.desktop.session.${project.id}`) : null;
    const main = sessions.find((session) => session.id === preferred) ?? firstMainSession(sessions);
    if (main) {
      await get().selectSession(main.id);
    } else if (options.autoCreateSession !== false) {
      await get().newSession();
    }
  },

  loadGroups: async () => {
    const { active, groups } = await api.groups();
    set({ activeGroup: active, groups });
  },

  setTarget: async (mode, id) => {
    if (project && id) {
      const target = mode === "single" ? `single:${id}` : id;
      const next = firstMainSession(get().sessions.filter((s) => s.groupId === target));
      if (next) await get().selectSession(next.id); else await createSession(target);
      return;
    }
    await api.setTarget(mode, id);
    const agents = await api.agents();
    const sessions = await api.listSessions();
    ++lifecycle.historyRequest;
    lifecycle.finishedAgents.clear();
    set({
      agents,
      sessions,
      graph: null,
      timeline: [],
      timelineSession: null,
      liveOrch: "",
      liveThinking: "",
      liveParts: {},
      runToolCalls: [],
      runProgress: null,
      terminalJobs: [],
      approvals: [],
      messages: [],
      sessionHistory: emptyHistory(get().sessionId),
    });
    const main = firstMainSession(sessions);
    if (main) {
      await get().selectSession(main.id);
    } else {
      await get().newSession();
    }
  },

  switchGroup: async (id) => {
    await api.switchGroup(id);
    const agents = await api.agents();
    // 组是交互对象：切组即切换会话上下文（会话归属组），自动选中该组最近会话
    const sessions = await api.listSessions();
    ++lifecycle.historyRequest;
    lifecycle.finishedAgents.clear();
    set({
      activeGroup: id,
      agents,
      sessions,
      graph: null,
      timeline: [],
      timelineSession: null,
      liveOrch: "",
      liveThinking: "",
      liveParts: {},
      runToolCalls: [],
      runProgress: null,
      terminalJobs: [],
      approvals: [],
      messages: [],
      sessionHistory: emptyHistory(get().sessionId),
    });
    await get().loadGroups();
    const main = firstMainSession(sessions);
    if (main) {
      await get().selectSession(main.id);
    } else {
      await get().newSession();
    }
  },

  createGroup: async (body) => {
    await api.createGroup(body);
    await get().loadGroups();
  },

  refreshAgents: async () => {
    const sequence = lifecycle.selectSeq;
    const agents = await api.agents(get().selectedSession?.groupId);
    if (!disposed && sequence === lifecycle.selectSeq) set({ agents });
  },

  clearSession: () => {
    lifecycle.pendingSuperHalt = null;
    ++lifecycle.selectSeq;
    ++lifecycle.stateRevision;
    ++lifecycle.historyRequest;
    lifecycle.finishedAgents.clear();
    connection.disconnect();
    set({ sessionId: null, selectedSession: null, sessionLoading: false, sessionError: null, sessionSelectionRevision: lifecycle.selectSeq, messages: [], sessionHistory: emptyHistory(null), graph: null, ledger: null, running: false,
      liveOrch: "", liveThinking: "", liveParts: {}, runToolCalls: [], runProgress: null, superHalt: null, terminalJobs: [], approvals: [],
      plan: null, planSession: null, planApplied: null, planPending: false, workflow: null, contextSources: null,
      contextGaps: [], todo: null, spawns: [], taskQueue: null, timeline: [], timelineSession: null, lastRecall: [], focusMessage: null });
  },

  selectSession: async (id, peerScope) => {
    // 代际守卫：快速切会话时旧请求的响应可能晚于新请求到达（网络乱序），
    // 旧快照整体覆盖会抹掉新状态（切页面后回复消失 bug 的一半根因）。
    // 每次选择递增序号，只有最新请求的响应才允许落盘。
    const seq = ++lifecycle.selectSeq;
    lifecycle.pendingSuperHalt = null;
    ++lifecycle.historyRequest;
    set({ sessionLoading: true, sessionError: null, sessionSelectionRevision: seq,
      sessionHistory: { ...get().sessionHistory, selectionRevision: seq, requestRevision: lifecycle.historyRequest, loading: false } });
    try {
    const wasSelected = get().sessionId === id;
    const activityRevision = lifecycle.stateRevision;
    // 同域重读不等待其他元数据。新范围先验证确切会话/项目，再启动独立历史读取。
    const historyRefresh = wasSelected && !peerScope ? refreshHistory(id) : null;
    // 原根和证据导航先核验本次实际选择的回执。外层预读不授权读取已换组/换项目的历史或图。
    const [initialGraph, session] = await Promise.all([peerScope ? null : api.graph(id), api.getSession(id)]);
    if (seq !== lifecycle.selectSeq || disposed) return;
    checkSession(session, id);
    if (peerScope) {
      const root = id === peerScope.rootId;
      if (!peerScope.workspace.trim() || session.workspace !== peerScope.workspace || session.groupId !== peerScope.groupId
        || session.groupType !== "peer" || session.collaborationId || (root ? session.parentSession && session.parentUpto == null
          : session.parentSession !== peerScope.rootId || session.parentUpto != null)) {
        throw new Error(tr(root ? "peer.rootChanged" : "peer.evidenceChanged"));
      }
    }
    // 人工打开资源时才读取其成员目录，侧栏默认变化不替换正在执行的成员。
    const [graph, agents] = await Promise.all([initialGraph ?? api.graph(id), api.agents(session.groupId)]);
    if (seq !== lifecycle.selectSeq || disposed) return;
    const snapshotIsCurrent = !wasSelected || lifecycle.stateRevision === activityRevision;
    if (project) {
      try { sessionStorage.setItem(`exm.desktop.session.${project.id}`, session.id); } catch { /* storage unavailable */ }
    }
    get().clearUnread(id);
    if (!wasSelected) lifecycle.finishedAgents.clear();
    set({
      sessionId: id,
      selectedSession: session,
      agents,
      ...(!wasSelected ? { messages: [], sessionHistory: emptyHistory(id) } : {}),
      ...(snapshotIsCurrent ? {
        graph: graph.nodes?.length ? graph : null,
        ledger: session.ledger,
        liveOrch: "",
        liveThinking: "",
        liveParts: {},
        runToolCalls: [],
        runProgress: null,
        terminalJobs: [],
        approvals: [],
        plan: null,
        planSession: id,
        superHalt: null,
        planApplied: null,
        planPending: false,
        workflow: null,
        contextSources: null,
        contextGaps: [],
        todo: null,
        spawns: [],
        taskQueue: null,
        timeline: [],
        timelineSession: null,
        running: session.running ?? (graph.nodes ?? []).some((n) => ["running", "dispatched", "syncing", "arbitrating"].includes(n.status)),
      } : { running: get().running }),
    });
    if (snapshotIsCurrent) {
      get().applyActivitySnapshot(id, session.activity?.events as WsEvent[] | undefined, session.terminalJobs, get().running);
    }
    // 计划模式：进会话拉取当前清单与模式位（后续靠 plan.* 事件增量刷新）
    void get().refreshPlan(id);
    // 工作流关联视图（capability-parity 4.6）：goal/spec/plan 只读徽标条
    void get().refreshWorkflow(id);
    // 上下文来源清单（capability-parity 6.3）：切会话即整表取；之后靠 context.sources* 事件失效刷新
    void get().refreshContextSources(id);
    // 任务清单回放（spec agent-todo）：todo 快照只由事件维护，切会话/刷新后
    // 从事件流尾部找回最近一次 todo.updated（含清空语义——找到空清单即无卡）
    const replayRevision = lifecycle.stateRevision;
    void api.sessionEvents(id, 200).then((evts) => {
      if (get().sessionId !== id || seq !== lifecycle.selectSeq) return;
      if (lifecycle.stateRevision === replayRevision && !get().running) set({ superHalt: latestSuperHalt(id, evts) });
      for (let i = evts.length - 1; i >= 0; i--) {
        const p = evts[i].payload as { type?: string; payload?: Record<string, unknown> } | undefined;
        if (p?.type === "todo.updated") {
          const d = (p.payload ?? {}) as Record<string, unknown>;
          set({
            todo: {
              count: Number(d.count ?? 0),
              doneCount: Number(d.doneCount ?? 0),
              allDone: Boolean(d.allDone),
              items: (d.items ?? []) as unknown as TodoItem[],
            },
          });
          break;
        }
      }
      // 任务队列回放：快照只由事件维护（与 todo 同口径），刷新后从事件尾恢复
      for (let i = evts.length - 1; i >= 0; i--) {
        const p = evts[i].payload as { type?: string; payload?: Record<string, unknown> } | undefined;
        if (p?.type === "task_queue.updated") {
          const d = (p.payload ?? {}) as Record<string, unknown>;
          set({
            taskQueue: {
              running: Number(d.running ?? 0),
              queued: Number(d.queued ?? 0),
              items: (d.items ?? []) as unknown as QueuedTaskItem[],
            },
          });
          break;
        }
      }
    }).catch(() => { /* 回放失败不阻断进会话 */ });
    // 内联审批恢复：approvals 只由 WS 事件维护，刷新/换页后清空——
    // approval.required 是纯广播事件不落事件流，无法回放；审批 API 的 pending 表
    // 自带 sessionId 归属，恢复【全部】pending 单（与 WS 直推口径一致——跨会话
    // 审批也恢复，卡上「跳转子会话」按钮承担归属导航）
    void get().refreshPendingApprovals();
    // 新范围先建立本代订阅，再开始历史；同域重读不重建原 WS 或刷新其活动归属。
    if (!wasSelected) connection.connect();
    const initialHistory = historyRefresh ?? refreshHistory(id);
    await initialHistory;
    } catch (error) {
      if (seq === lifecycle.selectSeq && !disposed) set({ sessionError: String(error) });
      throw error;
    } finally {
      if (seq === lifecycle.selectSeq && !disposed) set({ sessionLoading: false });
    }
  },

  refreshSessionMessages: (id) => refreshHistory(id),

  newSession: (target) => createSession(target ?? (project ? get().selectedSession?.groupId : options.sessionTarget?.() ?? undefined)),

  send: async (text, images, sendMode, agent, peer): Promise<boolean> => {
    const id = get().sessionId;
    if (!id || !text.trim()) return false;
    const selected = get().selectedSession;
    const isPeer = selected?.id === id && selected.groupType === "peer";
    if ((isPeer && (get().running || (selected?.parentSession && selected.parentUpto == null) || agent || images?.length || sendMode)) || (!isPeer && peer)) {
      message.error(tr(isPeer ? "peer.sendBlocked" : "peer.notPeer")); return false;
    }
    const peerOptions = isPeer ? { ...peer, instances: peer?.instances.length ? [...peer.instances] : get().agents.map((item) => item.identifier).sort() } : undefined;
    if (peerOptions && (peerOptions.instances.length < 2 || peerOptions.instances.length > 8
      || peerOptions.instances.some((id) => !get().agents.some((item) => item.identifier === id))
      || (peerOptions.reporterIndex != null && (!Number.isInteger(peerOptions.reporterIndex) || peerOptions.reporterIndex < 0 || peerOptions.reporterIndex >= peerOptions.instances.length)))) {
      message.error(tr("peer.rosterRequired")); return false;
    }
    const seq = lifecycle.selectSeq;
    lifecycle.stateRevision += 1;
    lifecycle.pendingSuperHalt = null;
    const label = images?.length ? tr("store.withImages", { text, n: images.length }) : text;
    const localMessageId = `local-${Date.now()}-${++lifecycle.localMessageSeq}`;
    const previousPreview = get().sessions.find((s) => s.id === id)?.lastMessagePreview;
    const wasRunning = get().running;
    set((s) => ({
      running: true,
      ...(wasRunning ? {} : {
        superHalt: null,
        liveOrch: "",
        liveThinking: "",
        liveParts: {},
        runToolCalls: [],
        runProgress: null,
        timeline: [],
        timelineSession: null,
        lastRecall: [],
      }),
      messages: [
        ...s.messages,
        {
          id: localMessageId,
          sessionId: id,
          role: "user",
          statements: [{ tag: "要求", text: label }],
          createdAt: new Date().toISOString(),
        },
      ],
    }));
    get().updateSessionPreview(id, label);
    let accepted = false;
    try {
      const result = await api.chat(id, text, images, isPeer ? undefined : sendMode ?? undefined, agent, peerOptions);
      if (!result.accepted) throw new Error("网关未受理消息");
      accepted = true;
    } catch (e) {
      // 发送失败（网络断/网关拒/会话忙）：running 复位 + 时间线错误条 + toast。
      // HTTP 层失败不会广播 run.error 事件，无此兜底则「执行中」转圈永挂、
      // 回到可编辑的输入框后重试，不保留一个无法区分已发送状态的本地消息。
      set((s) => s.sessionId !== id || lifecycle.selectSeq !== seq ? {} : {
        running: wasRunning ? s.running : false,
        messages: s.messages.filter((m) => m.id !== localMessageId),
        sessions: s.sessions.map((session) => session.id === id && session.lastMessagePreview === label
          ? { ...session, lastMessagePreview: previousPreview }
          : session),
        timeline: [...s.timeline, { kind: "error", text: tr("store.tl.error", { msg: String(e) }) }],
        timelineSession: id,
      });
      message.error(String(e));
    } finally {
      // 仅在请求已受理且草稿仍是本次发送内容时清除，保留失败或后续新输入。
      // 修 bug：历史版本逐会话存 exm.draft.<id>，现行复合存 exm.drafts JSON——
      // 此前只 removeItem 旧键而复合键未清，切视图重挂载后草稿初始化把
      // 已发送文本读回输入框。两处都清（旧键兜底 + 复合键同步）。
      const sid = id;
      if (accepted) {
        set((s) => {
          if (s.drafts[sid] !== text) return {};
          const drafts = { ...s.drafts, [sid]: "" };
          try { sessionStorage.setItem(scopedDraftKey(draftScope), JSON.stringify(drafts)); } catch { /* 隐私模式忽略 */ }
          return { drafts };
        });
        try {
          sessionStorage.removeItem(draftKey(sid));
        } catch { /* 隐私模式忽略 */ }
      }
    }
    return accepted;
  },

  saveConfig: async (body) => {
    await api.putConfig(body);
    set({ config: await api.getConfig() });
  },

  setWs: (ok) => set({ wsConnected: ok }),
  bumpMemory: () => set({ memoryVersion: get().memoryVersion + 1 }),

  decideApproval: async (id, approve, scope = "once") => {
    try {
      const result = await api.decideApproval(id, approve, scope);
      lifecycle.approvalRevision += 1;
      // 乐观移除（approval.resolved 事件到达时幂等）
      set({ approvals: get().approvals.filter((a) => a.approvalId !== id) });
      void get().refreshPendingApprovals();
      // 所有审批呈现共用这次状态更新；保留通知链路供其他客户端订阅。
      options.onEvent?.({ type: "approval.resolved", sessionId: "", payload: { approvalId: id } }, get());
      return result;
    } catch (e) {
      message.error(String(e));
      return null;
    }
  },

  /** 拉取计划清单（plan.item 事件高频到达时 300ms 防抖合并） */
  refreshPlan: async (sessionId) => {
    if (get().planSession !== sessionId) {
      set({ plan: null, planSession: sessionId, planApplied: null, planPending: false });
    }
    const stamp = Date.now();
    set({ planDirtyAt: stamp });
    await new Promise((r) => setTimeout(r, 300));
    if (get().planDirtyAt !== stamp) return; // 已有更新的一次拉取接管
    try {
      const info = await api.getPlan(sessionId);
      if (get().planSession === sessionId) set({ plan: info, planSession: sessionId });
    } catch { /* 会话删除等场景静默 */ }
  },

  /** 拉取工作流关联视图（capability-parity 4.6）：goal/spec/plan 只读快照 */
  refreshWorkflow: async (sessionId) => {
    try {
      const relation = await api.getWorkflow(sessionId);
      if (get().sessionId === sessionId) set({ workflow: relation });
    } catch { /* 会话删除等场景静默 */ }
  },

  /** 上下文来源清单（capability-parity 6.3）：只向 Core 取事实，不在前端拼状态。
   *  取不到时保持原值（初次失败即保持 null → 界面显示「暂不可用」，而不是空清单）。
   *  迟到的响应不落到别的会话上（切走后到达的清单丢弃）。 */
  refreshContextSources: async (sessionId) => {
    try {
      const r = await api.getContextSources(sessionId);
      if (get().sessionId === sessionId) set({ contextSources: r.sources, contextGaps: r.gaps ?? [] });
    } catch { /* 会话删除 / 项目会话未经项目连接等：保持原值 */ }
  },

  setContextSource: async (sessionId, key, disabled) => {
    // 不做乐观更新：「原状态」只有 Core 知道，前端猜会在失败时留下错的状态
    const r = await api.decideContextSource(sessionId, disabled ? "disable" : "enable", key);
    if (get().sessionId === sessionId) set({ contextSources: r.sources });
  },

  refreshContextSource: async (sessionId, key) => {
    const r = await api.decideContextSource(sessionId, "refresh", key);
    // 不在前端拼清单：单项刷新后整表重新向 Core 取（其余来源 Core 保证未动，
    // 顺序 / 原状态 / 禁用叠加都以 Core 为准）
    if (get().sessionId === sessionId) await get().refreshContextSources(sessionId);
    return "ok" in r ? { ok: r.ok, error: r.error ?? "" } : { ok: true, error: "" };
  },

  decidePlan: async (action, plan) => {
    const sid = get().sessionId;
    if (!sid) return;
    try {
      if (action === "approve") {
        const r = await api.decidePlan(sid, "approve");
        set({ planApplied: r.applied ?? [], planPending: false });
        message.success(tr("store.plan.approved", { n: String(r.okCount ?? 0) }));
      } else if (action === "reject") {
        await api.decidePlan(sid, "reject");
        set({ planPending: false });
        message.info(tr("store.plan.rejected"));
      } else {
        await api.decidePlan(sid, "setMode", plan);
      }
      await get().refreshPlan(sid);
    } catch (e) {
      message.error(String(e));
    }
  },

  clearSpawns: () => set({ spawns: [] }),
  applyActivitySnapshot: (sessionId, events, terminalJobs, running) => {
    if (get().sessionId !== sessionId) return;
    if (running === false || (running === true && events !== undefined)) lifecycle.finishedAgents.clear();
    const parsedJobs = orderTerminalJobs((terminalJobs ?? []).map(terminalSnapshot).filter((job): job is TerminalJobSnapshot => job !== null));
    set({
      ...(terminalJobs !== undefined ? { terminalJobs: parsedJobs } : {}),
      ...(running === true && events !== undefined ? {
        liveOrch: "", liveThinking: "", liveParts: {}, runToolCalls: [], runProgress: null,
        spawns: [], timeline: [], timelineSession: null,
      } : {}),
      ...(running === false
        ? { liveOrch: "", liveThinking: "", liveParts: {}, runToolCalls: [], runProgress: null }
        : {}),
    });
    if (running !== true || events === undefined) return;

    // This is a state-only replay of the server's bounded active-run snapshot. It
    // must not trigger API fetches, notifications, or make a stale snapshot active.
    lifecycle.replayingActivity = true;
    try {
      for (const event of events) {
        if (event.sessionId !== sessionId) continue;
        if (["run.progress", "orchestrator.token", "orchestrator.thinking", "unit.thinking", "unit.token", "unit.finished", "tool.call", "tool.result", "spawn.started", "spawn.finished", "terminal.started", "terminal.updated", "terminal.finished", "model.selected", "model.used", "dispatch.sent", "sync.received"].includes(event.type)) {
          get().handleEvent(event);
        }
      }
    } finally {
      lifecycle.replayingActivity = false;
    }
    // Events describe content/progress only; run state comes from the authoritative
    // session detail response, never from a historical event's implicit effects.
    set({ running: true, ...(terminalJobs !== undefined ? { terminalJobs: parsedJobs } : {}) });
  },

  navRequest: null,
  focusMessage: null,
  requestNav: (view, sessionId, messageId) =>
    set({
      navRequest: { view, sessionId, messageId, nonce: Date.now() },
      ...(sessionId && messageId
        ? { focusMessage: { sessionId, messageId, nonce: Date.now() } }
        : {}),
    }),
  markSessionsLoaded: () => set({ sessionsLoaded: true }),

  drafts: loadDrafts(draftScope),
  setDraft: (sessionId, text) => {
    set((s) => ({ drafts: { ...s.drafts, [sessionId]: text } }));
    try {
      const state = useExm.getState();
      sessionStorage.setItem(scopedDraftKey(draftScope), JSON.stringify(state.drafts));
    } catch { /* 隐私模式忽略 */ }
  },
  pendingApprovals: 0,
  refreshPendingApprovals: async () => {
    const request = ++lifecycle.approvalRequest;
    const revision = lifecycle.approvalRevision;
    try {
      const items = await api.listApprovals("pending", PENDING_APPROVAL_SNAPSHOT_LIMIT);
      if (disposed || request !== lifecycle.approvalRequest || revision !== lifecycle.approvalRevision) return;
      set({
        pendingApprovals: items.length,
        approvals: items.map((item) => ({ approvalId: item.id, agentId: item.agentId, command: item.command, sessionId: item.sessionId })),
      });
    } catch {
      /* 审批接口不可用时保持旧值 */
    }
  },
  updateSessionPreview: (sessionId, preview) => {
    const cur = get().sessionId;
    // 未读计数：非当前会话收到新末条（后台回复/通道消息）→ 未读 +1（当前会话即时已读）
    if (cur !== sessionId) {
      const n = (get().unreadCounts[sessionId] ?? 0) + 1;
      set((s) => ({ unreadCounts: { ...s.unreadCounts, [sessionId]: n } }));
    }
    set((s) => ({ sessions: s.sessions.map((x) => (x.id === sessionId ? { ...x, lastMessagePreview: preview, lastActiveAt: new Date().toISOString() } : x)) }));
  },
  /** 进入会话即清未读（切走再切回重新计数） */
  clearUnread: (sessionId) => {
    if (get().unreadCounts[sessionId]) {
      set((s) => {
        const next = { ...s.unreadCounts };
        delete next[sessionId];
        return { unreadCounts: next };
      });
    }
  },
  /** 全部已读：清空未读表（内存态，无需服务端对账） */
  markAllRead: () => {
    if (Object.keys(get().unreadCounts).length > 0) {
      set({ unreadCounts: {} });
    }
  },
  /** 会话置顶切换：乐观更新 + 服务端落库（失败回滚） */
  toggleSessionPin: async (sessionId, pinned) => {
    const prev = get().sessions;
    set({ sessions: prev.map((x) => (x.id === sessionId ? { ...x, pinned } : x)) });
    try {
      await api.pinSession(sessionId, pinned);
    } catch {
      const previous = prev.find((session) => session.id === sessionId)?.pinned;
      set((state) => ({ sessions: state.sessions.map((session) => session.id === sessionId ? { ...session, pinned: previous } : session) }));
    }
  },

  handleEvent: (evt) => {
    const p = evt.payload as Record<string, unknown>;
    if (evt.sessionId === get().sessionId && !lifecycle.replayingActivity) lifecycle.stateRevision += 1;
    if (evt.sessionId === get().sessionId && evt.type.startsWith("terminal.")) {
      const job = terminalSnapshot(p);
      if (job) {
        set({ terminalJobs: orderTerminalJobs([job, ...get().terminalJobs.filter((item) => item.taskId !== job.taskId)]) });
      }
      return;
    }
    // 审批集合跨会话同步；会话视图按来源筛选，不在无关会话中呈现或批量处理。
    if (evt.type === "approval.required") {
      lifecycle.approvalRevision += 1;
      // 待办集合与计数即时刷新（不依赖轮询周期）
      void get().refreshPendingApprovals();
      // Project clients only surface the server-filtered pending list, including child approvals.
      if (project) return;
      options.onEvent?.(evt, get());
      set({
        approvals: [
          ...get().approvals.filter((a) => a.approvalId !== String(p.approvalId)),
          {
            approvalId: String(p.approvalId),
            agentId: String(p.agentId ?? ""),
            command: String(p.command ?? ""),
            sessionId: evt.sessionId || undefined,
          },
        ],
      });
      return;
    }
    if (evt.type === "approval.resolved") {
      lifecycle.approvalRevision += 1;
      set({ approvals: get().approvals.filter((a) => a.approvalId !== String(p.approvalId)) });
      void get().refreshPendingApprovals();
      options.onEvent?.(evt, get());
      return;
    }
    // 任务清单（spec agent-todo）：todo.updated 快照（仅当前会话）
    if (evt.type === "todo.updated") {
      if (evt.sessionId === get().sessionId) {
        set({
          todo: {
            count: Number(p.count ?? 0),
            doneCount: Number(p.doneCount ?? 0),
            allDone: Boolean(p.allDone),
            items: ((p.items ?? []) as unknown as TodoItem[]),
          },
        });
      }
      return;
    }
    // 任务队列（task-queue）：入队/出队/状态回填实时快照
    if (evt.type === "task_queue.updated") {
      if (evt.sessionId === get().sessionId) {
        set({
          taskQueue: {
            running: Number(p.running ?? 0),
            queued: Number(p.queued ?? 0),
            items: (p.items ?? []) as unknown as QueuedTaskItem[],
          },
        });
      }
      return;
    }
    // 后台子任务卡（spec subagent-spawn WebUI 呈现）：started 建条目 / finished 收终态
    if (evt.type === "spawn.started" || evt.type === "spawn.finished") {
      if (evt.sessionId !== get().sessionId) return;
      const spawnId = String(p.spawnId ?? "");
      if (!spawnId) return;
      if (evt.type === "spawn.started") {
        // 只跟踪后台派生（同步派生的结果在工具调用内直接可见）
        if (!p.background) return;
        const preview = String(p.taskPreview ?? "");
        const fresh: SpawnBgItem = { spawnId, preview, status: "running", startedAt: Date.now() };
        set({ spawns: [fresh, ...get().spawns.filter((s) => s.spawnId !== spawnId)].slice(0, 20) });
        return;
      }
      // finished：更新终态；running 条目缺失时补建（事件先于 started 到达等边缘）
      const status = p.status === "done" ? "done" : p.status === "timeout" ? "timeout" : "failed";
      const existing = get().spawns.find((s) => s.spawnId === spawnId);
      const next: SpawnBgItem = existing
        ? { ...existing, status, resultPreview: String(p.summaryPreview ?? ""), finishedAt: Date.now() }
        : {
            spawnId,
            preview: String(p.taskPreview ?? p.summaryPreview ?? ""),
            status,
            resultPreview: String(p.summaryPreview ?? ""),
            startedAt: Date.now(),
            finishedAt: Date.now(),
          };
      set({ spawns: [next, ...get().spawns.filter((s) => s.spawnId !== spawnId)] });
      return;
    }
    // 上下文来源事件（capability-parity 6.3）：治理写操作（context.sources.updated）、
    // 单来源刷新（context.source.refreshed）与每轮注入点汇报（context.sources）都只作
    // 失效信号——清单整表向 Core 重取；前端不从事件载荷拼状态（载荷不含禁用叠加后的视图）
    if (evt.type === "context.sources.updated" || evt.type === "context.sources" || evt.type === "context.source.refreshed") {
      const sid = evt.sessionId || get().sessionId;
      if (sid && sid === get().sessionId) void get().refreshContextSources(sid);
      return;
    }
    // 计划事件（spec plan-mode：WebUI 卡片实时刷新，不靠轮询）
    // 卡片只跟随当前会话：子会话的计划条目不混入本视图（切过去自然加载）
    if (evt.type.startsWith("plan.")) {
      const sid = evt.sessionId || get().sessionId;
      if (!sid || sid !== get().sessionId) return;
      switch (evt.type) {
        case "plan.item":
          // 新条目累积：防抖拉取最新清单（条目可能连续到达）
          void get().refreshPlan(sid);
          break;
        case "plan.pending":
          set({ planPending: true });
          void get().refreshPlan(sid);
          break;
        case "plan.mode":
          // agent 经 plan__mode 工具切换模式（plan-mode-tools）：plan 接口返回 mode 位，
          // 防抖拉取刷新徽标（reason 由工具结果呈现给用户，前端不重复展示）
          void get().refreshPlan(sid);
          break;
        case "plan.approved":
          // 回放中：applied 事件会带逐条结果
          set({ planPending: false });
          break;
        case "plan.rejected":
          set({ planPending: false });
          void get().refreshPlan(sid);
          break;
        case "plan.applied":
          // 事件逐条发出（每 payload 单项）：增量累积成回放结果
          set({
            planApplied: [
              ...(get().planApplied ?? []),
              {
                itemId: String(p.itemId ?? ""),
                tool: String(p.tool ?? ""),
                target: String(p.target ?? ""),
                ok: Boolean(p.ok),
              },
            ],
            planPending: false,
          });
          void get().refreshPlan(sid);
          break;
      }
      return;
    }
    if (evt.type.startsWith("device.")) {
      const confirmed = evt.type === "device.audit" && p?.action === "camera.confirm" && !p.errorCategory
        && typeof p.deviceId === "string" && typeof p.requestId === "string" && p.sessionId === evt.sessionId;
      set({ deviceVersion: get().deviceVersion + 1, deviceConfirmation: confirmed
        ? { session: evt.sessionId, device: p.deviceId as string, request: p.requestId as string } : undefined });
      return;
    }
    // Open media forms keep their original session, even when another session
    // becomes selected. Only invalidate metadata; never replay a command.
    if (evt.type.startsWith("media.") || ["run.started", "run.finished", "run.error"].includes(evt.type)) {
      set({ mediaVersion: get().mediaVersion + 1 });
    }
    if (evt.sessionId !== get().sessionId) return;
    if (!lifecycle.replayingActivity && (evt.type === "run.started" || evt.type === "run.progress" || evt.type === "user.message"
      || evt.type === "orchestrator.token" || evt.type === "orchestrator.thinking"
      || ((evt.type === "unit.token" || evt.type === "unit.thinking") && p.direct))) {
      lifecycle.pendingSuperHalt = null;
      set({ superHalt: null });
    }
    if (evt.type.startsWith("instructions.")) {
      set({ instructionMemoryVersion: get().instructionMemoryVersion + 1 });
    }
    if (evt.type.startsWith("context.prune.")) {
      set({ contextPruningVersion: get().contextPruningVersion + 1 });
      return;
    }
    if (evt.type.startsWith("peer.")) {
      set({ peerVersion: get().peerVersion + 1 });
      return;
    }
    switch (evt.type) {
      case "super.halt": {
        const halt = superHaltFromPayload(evt.sessionId, evt.payload);
        if (!lifecycle.replayingActivity) lifecycle.pendingSuperHalt = halt;
        set({ superHalt: halt });
        break;
      }
      case "run.progress": {
        const stage = p.stage;
        if (stage !== "preparing" && stage !== "planning" && stage !== "working" && stage !== "model") break;
        set({ superHalt: null, running: lifecycle.replayingActivity ? get().running : true, runProgress: {
          stage,
          message: String(p.message ?? ""),
          ...(typeof p.agentId === "string" ? { agentId: p.agentId } : {}),
          ...(typeof p.announce === "boolean" ? { announce: p.announce } : {}),
        } });
        break;
      }
      case "model.selected":
      case "model.used": {
        const model = [p.profile, p.model].filter(Boolean).join("/");
        const text = evt.type === "model.used" ? tr("routing.used", { agent: String(p.agentId ?? ""), model }) : tr("routing.selected", {
          agent: String(p.agentId ?? ""), purpose: tr(`routing.purpose.${p.purpose ?? "chat"}`), model,
          reason: String(p.reason || tr("routing.manualReason")),
        });
        set({ timelineSession: evt.sessionId, timeline: [...get().timeline, { kind: "model", agentId: String(p.agentId ?? ""), text }] });
        break;
      }
      case "orchestrator.token":
        set({ running: true, liveOrch: get().liveOrch + String(p.delta ?? "") });
        break;
      case "orchestrator.thinking":
        set({ running: true, liveThinking: get().liveThinking + String(p.delta ?? "") });
        break;
      case "unit.thinking": {
        if (p.direct) set({ running: true });
        const agent = String(p.agentId ?? "");
        lifecycle.finishedAgents.delete(agent);
        set({ liveParts: appendPart(get().liveParts, agent, { kind: "thinking", text: String(p.delta ?? "") }) });
        break;
      }
      case "tool.call": {
        // 活动快照和 WS 增量可能包含同一调用。保留已经收到的结果，也不要再追加一个过程片段。
        if (get().runToolCalls.some((item) => item.callId === String(p.callId))) break;
        const call: ToolCallItem = {
          callId: String(p.callId),
          agentId: String(p.agentId ?? ""),
          tool: String(p.tool ?? ""),
          args: (p.args ?? {}) as Record<string, unknown>,
          status: "running",
        };
        set({
          runToolCalls: [...get().runToolCalls, call],
          liveParts: appendPart(get().liveParts, String(p.agentId ?? ""), { kind: "tool", callId: call.callId }),
        });
        break;
      }
      case "tool.result": {
        const callId = String(p.callId);
        set({
          runToolCalls: get().runToolCalls.map((c) =>
            c.callId === callId
              ? {
                  ...c,
                  status: p.ok ? "ok" : "error",
                  durationMs: Number(p.durationMs ?? 0),
                  summary: String(p.summary ?? "").slice(0, 400),
                  images: (p.images ?? []) as string[],
                }
              : c,
          ),
        });
        break;
      }
      case "unit.token": {
        if (p.direct) set({ running: true });
        const agent = String(p.agentId ?? "");
        lifecycle.finishedAgents.delete(agent);
        set({ liveParts: appendPart(get().liveParts, agent, { kind: "text", text: String(p.delta ?? "") }) });
        break;
      }
      case "unit.finished": {
        if (p.direct && !lifecycle.replayingActivity) set({ superHalt: consumeSuperHalt(evt.sessionId, evt.payload, true) });
        if (p.direct && !lifecycle.replayingActivity) set({ running: false });
        // 先保留本轮实时段；只有同代、未被新活动覆盖的持久历史应用后才移除。
        const agent = String(p.agentId ?? "");
        const sid2 = evt.sessionId;
        if (lifecycle.replayingActivity) {
          // 活跃快照的已结束子执行不再是实时段；回放本身不触发历史读取。
          const parts = { ...get().liveParts }; delete parts[agent];
          lifecycle.finishedAgents.delete(agent); set({ liveParts: parts }); break;
        }
        lifecycle.finishedAgents.add(agent);
        void get().refreshSessionMessages(sid2);
        break;
      }
      case "graph.updated":
        set({ graph: p as unknown as TaskGraph });
        break;
      case "dispatch.sent": {
        const childSessionId =
          typeof p.childSessionId === "string" && p.childSessionId ? String(p.childSessionId) : undefined;
        set({
          timelineSession: evt.sessionId,
          timeline: [
            ...get().timeline,
            {
              kind: "dispatch",
              agentId: String(p.agentIdentifier),
              nodeId: String(p.nodeId),
              childSessionId,
              text: tr("store.tl.dispatch", { agent: String(p.agentIdentifier), node: String(p.nodeId) }),
            },
          ],
        });
        // 子会话是运行中新出现的会话：列表补拉一次（派发频率低，开销可忽略）
        if (!lifecycle.replayingActivity && childSessionId && !get().sessions.some((s) => s.id === childSessionId)) {
          const sequence = lifecycle.selectSeq;
          const target = options.sessionTarget?.(); const targetRevision = options.sessionTargetRevision?.();
          void api
            .listSessions()
            .then((list) => {
              if (!disposed && sequence === lifecycle.selectSeq && target === options.sessionTarget?.()
                && targetRevision === options.sessionTargetRevision?.() && list.every(belongs)) {
                set((state) => ({ sessions: state.selectedSession && !list.some((session) => session.id === state.selectedSession!.id)
                  ? [state.selectedSession, ...list] : list }));
              }
            })
            .catch(() => {
              /* 列表补拉失败静默 */
            });
        }
        break;
      }
      case "sync.received": {
        const report = p.report as {
          sourceAgent: string;
          taskNodeId: string;
          summary: string;
          confidence: number;
        };
        const parts = { ...get().liveParts };
        delete parts[report.sourceAgent];
        set({
          liveParts: parts,
          timelineSession: evt.sessionId,
          timeline: [
            ...get().timeline,
            {
              kind: "sync",
              agentId: report.sourceAgent,
              nodeId: report.taskNodeId,
              text: tr("store.tl.sync", { agent: report.sourceAgent, summary: report.summary.slice(0, 80), conf: report.confidence }),
            },
          ],
        });
        break;
      }
      case "memory.recall": {
        const hits = (p.hits ?? []) as RecallHit[];
        set({
          lastRecall: hits,
          timelineSession: evt.sessionId,
          timeline: [...get().timeline, { kind: "memory", text: tr("store.tl.memory", { n: hits.length }) }],
        });
        break;
      }
      case "memory.written": {
        const entries = (p.entries ?? []) as unknown[];
        set({
          timelineSession: evt.sessionId,
          timeline: [
            ...get().timeline,
            {
              kind: "memory",
              text: tr("store.tl.memoryWrite", { n: entries.length, pinned: Number(p.pinned ?? 0) }),
            },
          ],
        });
        get().bumpMemory();
        break;
      }
      case "arbitration.required":
        set({
          timelineSession: evt.sessionId,
          timeline: [
            ...get().timeline,
            { kind: "arbitration", text: tr("store.tl.arbitration") },
          ],
        });
        break;
      case "ledger.updated":
        set({ ledger: p as unknown as SessionLedger });
        break;
      case "run.finished": {
        if (lifecycle.replayingActivity) break;
        lifecycle.finishedAgents.clear();
        options.onEvent?.(evt, get());
        const statements = (p.statements ?? []) as Statement[];
        // Registration metadata only; no byte read, generic asset URL or upload.
        const artifacts = (Array.isArray(p.artifacts) ? p.artifacts : []) as ArtifactItem[];
        const id = get().sessionId!;
        const toolCalls = get().runToolCalls;
        const thinking = get().liveThinking;
        set({
          running: false,
          liveOrch: "",
          liveThinking: "",
          liveParts: {},
          runToolCalls: [],
          runProgress: null,
          superHalt: consumeSuperHalt(evt.sessionId, evt.payload, true),
          ...(p.artifactSourceStatus === "unavailable" ? { timelineSession: evt.sessionId,
            timeline: [...get().timeline, { kind: "error" as const, text: tr("media.sourceUnavailable") }] } : {}),
          messages: [
            ...get().messages,
            {
              id: `fin-${Date.now()}`,
              sessionId: id,
              role: "orchestrator",
              agentId: typeof p.agentId === "string" ? p.agentId : "orchestrator",
              statements,
              toolCalls: toolCalls.length > 0 ? toolCalls : undefined,
              thinking: thinking.trim() ? thinking : undefined,
              artifacts: artifacts.length > 0 ? artifacts : undefined,
              createdAt: new Date().toISOString(),
            },
          ],
        });
        const finText = statements.map((st) => st.text).join(" ");
        if (finText.trim()) get().updateSessionPreview(id, finText);
        // 权威回填：最终消息含服务端留存的有序步骤（本地乐观消息只带聚合过程）
        void get().refreshSessionMessages(id);
        break;
      }
      case "cron.finished": {
        options.onEvent?.(evt, get());
        set({
          timelineSession: evt.sessionId,
          timeline: [...get().timeline, { kind: "cron", text: tr("store.tl.cron", { name: String(p.jobName ?? ""), status: String(p.status ?? "") }) }],
        });
        break;
      }
      case "run.error":
        if (lifecycle.replayingActivity) break;
        lifecycle.finishedAgents.clear();
        set({
          running: false,
          superHalt: consumeSuperHalt(evt.sessionId, evt.payload),
          liveOrch: "",
          liveThinking: "",
          liveParts: {},
          runToolCalls: [],
          runProgress: null,
          timelineSession: evt.sessionId,
          timeline: [...get().timeline, { kind: "error", text: tr("store.tl.error", { msg: String(p.message) }) }],
        });
        break;
      // 工具预算熔断（agent-budget-audit）：消息流内联提示——说明本轮为何停止。
      // reason 文案后端已定稿；模型收束前可能连续多次拦截，相邻重复只提示一次。
      case "tool.budget": {
        const reason = String(p.reason ?? "");
        const last = get().timeline[get().timeline.length - 1];
        if (!last || last.kind !== "budget" || last.text !== reason) {
          set({
            timelineSession: evt.sessionId,
            timeline: [...get().timeline, { kind: "budget", text: reason }],
          });
        }
        break;
      }
    }
  },
}));
const connection = socketRuntime(lifecycle, api, serverBase, accessKey, useExm.getState, useExm.setState, () => disposed, checkSession);
return Object.assign(useExm, {
  reconnect: () => connection.reconnect(),
  dispose: () => {
    disposed = true;
    ++lifecycle.selectSeq;
    ++lifecycle.historyRequest;
    ++lifecycle.approvalRequest;
    connection.dispose();
  },
});
}

export type ExmStore = ReturnType<typeof createExmStore>;
