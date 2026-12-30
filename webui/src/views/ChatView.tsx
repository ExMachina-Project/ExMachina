/** 对话视图（整合控制台）：左栏 = 会话列表；右侧 = 消息流 + 实时流 + 输入 */
import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Alert, Badge, Button, Card, Dropdown, Input, Modal, message } from "antd";
import { ApartmentOutlined, ArrowLeftOutlined, BellOutlined, CloudUploadOutlined, DeleteOutlined, DeploymentUnitOutlined, EditOutlined, ExportOutlined, InboxOutlined, MessageOutlined, MoreOutlined, PaperClipOutlined, PlusOutlined, PushpinOutlined, RobotOutlined, SearchOutlined, TeamOutlined, UnorderedListOutlined, UserOutlined } from "@ant-design/icons";
import { createPortal } from "react-dom";
import { useIsNarrow, NARROW_QUERY } from "../useIsNarrow";
import { ChatMessages } from "./chat/ChatMessages";
import { ChatComposer } from "./chat/ChatComposer";
import { PeerBoard } from "../../../client/src/components/PeerBoard";
import { ContextPruningPanel } from "../../../client/src/components/ContextPruningPanel";
import { contextPruningApi } from "../api/contextPruning";
import { InstructionMemoryPanel } from "../../../client/src/components/InstructionMemoryPanel";
import { MediaDeliveryPanel } from "../../../client/src/components/MediaDeliveryPanel";
import { mediaApi } from "../api/media";
import { instructionsApi } from "../api/instructions";
import { PeerStartSelector } from "../../../client/src/components/PeerStartSelector";
import type { PeerStartOptions } from "../../../client/src/api/peer";
import { peerApi } from "../api/peer";
import { useChatStream } from "../hooks/useChatStream";
import { useAttachments } from "../hooks/useAttachments";
import { useSubbarSlot } from "../components/Subbar";

import { api, type LlmProfile, authHeaders, serverBase } from "../api";
import { isTaskSideTitle } from "../session";
import { useExm, type TimelineItem } from "../store";
import { useT } from "../i18n/core";
import { relativeTime } from "../time";
import { openOperationTargetSession, refreshOperationScope, useOperationContext, useOperationScope } from "../operationContext";
import { ReadState, ScopeBadge } from "../components/PageState";

interface TargetInfo { mode: "group" | "single"; id: string; name?: string }

function sessionTarget(
  binding: string | undefined,
  groups: { id: string; name: string; primary?: string }[],
  agents: { identifier: string; name: string }[],
  directory: { kind: "single" | "group"; id: string; name: string }[],
): TargetInfo | null {
  if (!binding) return null;
  if (binding.startsWith("single:")) {
    const id = binding.slice("single:".length);
    const known = directory.find((item) => item.kind === "single" && item.id === id);
    const agent = agents.find((item) => item.identifier === id);
    return { mode: "single", id, name: known?.name ?? agent?.name ?? id };
  }
  const group = groups.find((item) => item.id === binding);
  const known = directory.find((item) => item.kind === "group" && item.id === binding);
  return { mode: "group", id: binding, name: known?.name ?? group?.name ?? binding };
}

import { PlanCard } from "../components/PlanCard";
import { ContextSourcesCard } from "../components/ContextSourcesCard";
import { TaskGraphDag } from "../components/TaskGraphDag";
import { Markdown } from "../components/Markdown";
import { AsciiMeter } from "../components/Ascii";
import { mentionCandidates, type MentionState } from "../components/FileMention";
import { workbenchTree, type WorkbenchNode } from "../api";
import { copyText } from "../components/Markdown";
import { MessageProcess } from "../components/ProcessSteps";
import { TimelineTag } from "../components/TimelineTag";
import { SkeletonList } from "../components/SkeletonList";
import { TurnOps } from "../components/HistoryOps";
import { SessionManagementDrawer } from "../components/SessionManagementDrawer";
import { AgentWorkDrawer } from "../components/AgentWorkDrawer";
import { SessionApprovalsDrawer } from "../components/SessionApprovalsDrawer";
import { SuperAgentStatus } from "../../../client/src/components/SuperAgentStatus";

import type { ChatMessage } from "../types";

export function MessageBubble({ m, turn, ops, orchLabel }: { m: ChatMessage; turn?: number; ops?: React.ReactNode; orchLabel?: string }): React.ReactElement {
  const tb = useT();
  const isUser = m.role === "user";
  // 自动任务标记：agentId 带 auto: 前缀的 user 消息是系统自动内容（视频观看等），非真人输入
  const autoOrigin = isUser && m.agentId?.startsWith("auto:") ? m.agentId.slice(5) : null;
  // 群聊发送者：agentId 带 im: 前缀 = 外部群聊真人发言者（消息头署名，正文保持纯净）
  const imSender = isUser && m.agentId?.startsWith("im:") ? m.agentId.slice(3) : null;
  // 群聊旁听：agentId 带 imctx: 前缀 = 门控期记录的他人群消息（Agent 可见上下文，非直接指令）
  const ambientSender = isUser && m.agentId?.startsWith("imctx:") ? m.agentId.slice(6) : null;
  // 运行中引导（capability-parity 3.5）：agentId 带 steer: 前缀 = 轮次运行中插入的
  // steering 输入——不另起轮次，只引导当前任务；刷新后靠此标记区分普通输入
  const steerSource = isUser && m.agentId?.startsWith("steer:") ? m.agentId.slice(6) : null;
  const title = isUser
    ? autoOrigin
      ? tb("chat.role.auto")
      : ambientSender !== null
        ? ambientSender || tb("chat.role.ambient")
        : steerSource !== null
          ? tb("chat.role.steer")
          : imSender ?? tb("chat.role.user")
    : m.role === "orchestrator"
      ? (orchLabel ?? tb("chat.role.orchestrator"))
      : (m.agentId ?? tb("chat.role.system"));
  const time = relativeTime(m.createdAt);
  return (
    <Card
      size="small"
      data-message-id={m.id}
      className={`msg-bubble ${isUser ? "msg-user" : "msg-agent"}`}
    >
      <div className="msg-head">
        {isUser ? <UserOutlined /> : <RobotOutlined />} <b>{title}</b>
        {autoOrigin && <span className="auto-tag">{autoOrigin}</span>}
        {ambientSender !== null && <span className="auto-tag ambient-tag">{tb("chat.role.ambient")}</span>}
        {steerSource !== null && <span className="auto-tag steer-tag">{steerSource || "steering"}</span>}
        {turn != null && <span className="msg-turn mono">#{turn}</span>}
        {time && <span className="msg-time mono">{time}</span>}
        <button
          className="msg-copy"
          title={tb("chat.copy")}
          onClick={async () => {
            const text = m.statements.map((st) => st.text).join("\n\n");
            if (await copyText(text)) {
              message.success(tb("chat.copied"));
            }
          }}
        >
          ⧉
        </button>
        {ops && <span className="msg-ops">{ops}</span>}
      </div>
      <MessageProcess
        thinking={m.thinking}
        steps={m.steps}
        toolCalls={m.toolCalls}
        labelThinking={(n) => tUsage(tb, n)}
        labelTools={(n) => tb("chat.usedTools", { n: String(n) })}
        sessionId={m.sessionId}
        turn={m.turn ?? turn}
      />
      <Markdown text={m.statements.map((s) => s.text).join("\n\n")} />
      {/* Event metadata does not authorize bytes. Never auto-read generated
          files or synthesize generic asset URLs from these historical paths. */}
      {m.artifacts && m.artifacts.length > 0 && (
        <div className="msg-artifacts">
          <span className="msg-artifact file"><PaperClipOutlined />{tb("media.registeredHint")}</span>
        </div>
      )}
    </Card>
  );
}

/** 思考栏摘要文案（OpenCode 口径：使用了 N 个思考；本地思维流以字数计量） */
function tUsage(tb: (k: string, v?: Record<string, string>) => string, chars: number): string {
  return tb("chat.usedThinking", { n: String(chars) });
}

/** 时间线行（派发/回流/记忆/裁决…）：派发条目带「查看子会话」跳转（子个体过程流入口） */
function TimelineRows({ items, tb, onOpenSub }: { items: TimelineItem[]; tb: (k: string, v?: Record<string, string>) => string; onOpenSub: (id: string) => void }): React.ReactElement {
  return (
    <>
      {items.map((tl, i) => (
        <div key={`tl-${i}`} className={`timeline-item tl-${tl.kind}`}>
          <TimelineTag kind={tl.kind} ns="chat" />
          <span className="tl-text">{tl.text}</span>
          {tl.childSessionId && (
            <button
              className="tl-sub-link"
              onClick={(e) => {
                e.stopPropagation();
                onOpenSub(tl.childSessionId!);
              }}
            >
              {tb("chat.openSubSession")} →
            </button>
          )}
        </div>
      ))}
    </>
  );
}

/** 相对时间已提取到 src/time.ts（列表场景共用） */
export { relativeTime } from "../time";

export function ChatView(): React.ReactElement {
  const t = useT();
  const {     messages, focusMessage, liveOrch, liveThinking, liveParts, runToolCalls, runProgress, terminalJobs, approvals,
    timeline, timelineSession, running, send, wsConnected, decideApproval,
    sessions, sessionId, selectSession, sessionLoading, sessionError, sessionSelectionRevision,
    groups, activeGroup, agents, selectedSession,
    toggleSessionPin, unreadCounts, markAllRead,
    loadGroups,
    sessionsLoaded,
    plan, planApplied, planPending, decidePlan,
    workflow,
    contextSources, contextGaps, setContextSource, refreshContextSource,
    todo,
    taskQueue,
    spawns, clearSpawns,
    graph, peerVersion, contextPruningVersion, instructionMemoryVersion, mediaVersion, superHalt,
  } = useExm();
  const operationDirectory = useOperationContext((state) => state.directory);
  const operationTarget = useOperationContext((state) => state.target);
  const operationStatus = useOperationContext((state) => state.status);
  const operationScope = useOperationScope();
  const [openingTarget, setOpeningTarget] = useState(false);
  const openingTargetRef = useRef(false);
  const canOpenTarget = operationStatus === "ready" && Boolean(operationTarget && operationDirectory.some((item) => item.kind === operationTarget.kind && item.id === operationTarget.id));
  const openTarget = async (create: boolean) => {
    if (openingTargetRef.current || !canOpenTarget) return;
    openingTargetRef.current = true;
    setOpeningTarget(true);
    try { if (await openOperationTargetSession(create)) setScreen("thread"); }
    catch (error) { message.error(String(error)); }
    finally { openingTargetRef.current = false; setOpeningTarget(false); }
  };
  const streamKey = useMemo(() => ({ liveOrch, liveThinking, liveParts, runToolCalls, timeline, runProgress, terminalJobs, spawns }), [liveOrch, liveThinking, liveParts, runToolCalls, timeline, runProgress, terminalJobs, spawns]);
  const { bottomRef, stickRef, showBottomBtn, usage } = useChatStream(sessionId ?? undefined, messages, running, approvals, streamKey);
  const { images, addImage, removeImage, setImages } = useAttachments(sessionId);

  // 会话编排图内嵌（graph-inline）：当前会话有编排图时在消息流上方给可折叠卡——
  // 看图不必跳「编排」页（那页保留全局会话切换视角）
  const [dagOpen, setDagOpen] = useState(true);
  // 上下文来源卡（6.3）：清单每次向 Core 取（null = 尚未成功拉取过）；
  // 写操作的回执如实呈现——刷新失败是 Core 的 200 + ok=false，不是异常
  const onContextDisable = useCallback((key: string) => {
    const sid = sessionId;
    if (!sid) return;
    setContextSource(sid, key, true).catch((e: unknown) => message.error(t("ctx.actionFailed", { error: String(e).slice(0, 160) })));
  }, [sessionId, setContextSource, t]);
  const onContextEnable = useCallback((key: string) => {
    const sid = sessionId;
    if (!sid) return;
    setContextSource(sid, key, false).catch((e: unknown) => message.error(t("ctx.actionFailed", { error: String(e).slice(0, 160) })));
  }, [sessionId, setContextSource, t]);
  const onContextRefresh = useCallback(async (key: string) => {
    const sid = sessionId;
    if (!sid) return;
    try {
      const { ok, error } = await refreshContextSource(sid, key);
      const isFile = contextSources?.find((s) => s.key === key)?.kind === "file";
      if (!ok) {
        message.warning(t("ctx.refreshFailed", { key, error }));
      } else if (isFile) {
        message.success(t("ctx.refreshOk", { key }));
      } else {
        message.info(t("ctx.refreshObserved", { key }));
      }
    } catch (e) {
      message.error(t("ctx.actionFailed", { error: String(e).slice(0, 160) }));
    }
  }, [sessionId, refreshContextSource, contextSources, t]);
  const [profiles, setProfiles] = useState<LlmProfile[]>([]);
  const [activeProfileId, setActiveProfileId] = useState("");
  // 会话管理抽屉操作（归档/恢复/删除/重命名/置顶）后同步左栏：轻量重拉列表
  // （同一后端事实源；归档态在服务端默认过滤，左栏自然隐藏）
  useEffect(() => {
    const h = () => { void refreshOperationScope(); };
    window.addEventListener("exm:flows-refresh", h);
    return () => { window.removeEventListener("exm:flows-refresh", h); };
  }, []);
  useEffect(() => {
    api.llmProfiles().then((r) => {
      setProfiles(r.profiles);
      setActiveProfileId(r.active);
    }).catch(() => undefined);
  }, []);

  // 检索命中定位（session-search）：消息就绪后滚动到目标消息并短暂高亮；
  // 切到其它会话时丢弃过期请求（导航可能晚于用户再次切换）。
  useEffect(() => {
    if (!focusMessage) return;
    if (focusMessage.sessionId !== sessionId) {
      useExm.setState({ focusMessage: null });
      return;
    }
    if (!messages.length) return;
    const el = document.querySelector<HTMLElement>(
      `[data-message-id="${focusMessage.messageId}"]`,
    );
    if (!el) {
      useExm.setState({ focusMessage: null });
      return;
    }
    el.scrollIntoView({ block: "center" });
    el.classList.add("msg-flash");
    const timer = setTimeout(() => {
      el.classList.remove("msg-flash");
      useExm.setState({ focusMessage: null });
    }, 1600);
    return () => {
      clearTimeout(timer);
      el.classList.remove("msg-flash");
    };
  }, [focusMessage, sessionId, messages]);

  const [text, setText] = useState("");
  const [peerChoice, setPeerChoice] = useState<{ session: string; options: PeerStartOptions } | null>(null);
  const sendPendingRef = useRef(false);
  /** `@` 文件提及（对话即编码）：输入 @ 触发候选弹层，选中插入路径 */
  const [mention, setMention] = useState<MentionState>({ open: false, query: "", start: 0 });
  const [mentionIdx, setMentionIdx] = useState(0);
  const [mentionNodes, setMentionNodes] = useState<WorkbenchNode[]>([]);
  const [mentionLoading, setMentionLoading] = useState(false);
  const [mentionLoaded, setMentionLoaded] = useState(false);
  const mentionSeqRef = useRef(0);
  const [sessionFilter, setSessionFilter] = useState("");
  /** 会话管理直接从对话打开，列表与消息流保持同一上下文。 */
  const [sessionManagerOpen, setSessionManagerOpen] = useState(false);
  const [agentWorkOpen, setAgentWorkOpen] = useState(false);
  const [approvalsOpen, setApprovalsOpen] = useState(false);
  const sessionApprovals = approvals.filter((item) => sessionId && item.sessionId === sessionId);
  useEffect(() => { setApprovalsOpen(false); }, [sessionId]);
  /** 竖屏导航 = 列表页 / 会话页 两个独立页面（对标主流移动端）：
   *  进入应用先落在会话列表，点某条会话才进入该会话页，会话页有返回按钮回到列表。
   *  带深链（#/chat/<id>）时直接进会话页；桌面端两栏并排，screen 恒为 thread。 */
  const narrow = useIsNarrow();
  /** 桌面端：页面侧栏 portal 到二级侧边栏；窄屏仍在页内（列表页/会话页切换） */
  const subbarSlot = useSubbarSlot();
  // 首屏偏好：窄屏默认落在列表页（深链 #/chat/<id> 直接进会话页）。
  // 注意不要用 effect 在首帧纠正 screen——matchMedia 在懒加载 chunk 落地时可能
  // 还没稳定，一次 setScreen("thread") 就会把用户永远留在会话页（实测复现）。
  const [screenPref, setScreenPref] = useState<"list" | "thread">(() => {
    if (typeof window === "undefined" || !window.matchMedia(NARROW_QUERY).matches) return "thread";
    return /^#\/chat\/[^/]/.test(window.location.hash) ? "thread" : "list";
  });
  const screen: "list" | "thread" = narrow ? screenPref : "thread";
  const setScreen = setScreenPref;
  const [renaming, setRenaming] = useState<{ id: string; title: string } | null>(null);
  /** 上箭头召回的游标（null = 未处于召回态） */
  const recallIdxRef = useRef<number | null>(null);
  // 子会话 = 派发运行台账：只读查看子个体过程流（不允许在子会话里开工新轮次）
  const isSubSession = Boolean((selectedSession?.groupType === "peer" && selectedSession.parentSession && selectedSession.parentUpto == null) || sessions.find((s) => s.id === sessionId)?.title.startsWith("sub:"));

  const doSend = () => {
    if (isSubSession || sendPendingRef.current) return;
    if (text.trim()) {
      const submittedText = text;
      const submittedImages = [...images];
      if (sessionId) useExm.getState().setDraft(sessionId, submittedText);
      sendPendingRef.current = true;
      void send(submittedText, submittedImages, undefined, undefined, peerChoice?.session === sessionId ? peerChoice.options : undefined)
        .then((accepted) => {
          if (!accepted) return;
          if (useExm.getState().sessionId === sessionId) {
            setText((current) => current === submittedText ? "" : current);
          }
          setImages((current) => {
            const remaining = [...current];
            for (const submitted of submittedImages) {
              const index = remaining.indexOf(submitted);
              if (index >= 0) remaining.splice(index, 1);
            }
            return remaining;
          });
        })
        .finally(() => {
          sendPendingRef.current = false;
        });
    }
  };

  // 切会话恢复草稿（chat-ergonomics）
  useEffect(() => {
    if (!sessionId) return;
    setText(useExm.getState().drafts[sessionId] ?? "");
    recallIdxRef.current = null;
    setMention({ open: false, query: "", start: 0 });
    mentionSeqRef.current += 1;
    setMentionNodes([]);
    setMentionLoaded(false);
    setMentionLoading(false);
  }, [sessionId]);

  /** 检测输入末尾的 `@提及` 片段：光标前最近一个未被空格隔断的 @ 起段即触发 */
  const detectMention = useCallback((value: string, caret: number) => {
    const before = value.slice(0, caret);
    const at = before.lastIndexOf("@");
    if (at < 0 || (at > 0 && !/\s/.test(before[at - 1]))) {
      setMention((m) => ({ ...m, open: false }));
      return;
    }
    const seg = before.slice(at + 1);
    // 触发词不含空白与第二个 @；超长视为普通文本（误触保护）
    if (seg.length > 48 || /[\s@]/.test(seg)) {
      setMention((m) => ({ ...m, open: false }));
      return;
    }
    setMention({ open: true, query: seg, start: at });
  }, []);

  /** Cache an empty tree too; otherwise an open popup repeatedly fetches an empty workspace. */
  useEffect(() => {
    if (!mention.open || mentionLoaded || mentionLoading) return;
    const seq = ++mentionSeqRef.current;
    setMentionLoading(true);
    void workbenchTree("", 6)
      .then((r) => {
        if (seq !== mentionSeqRef.current) return;
        setMentionNodes(r.nodes);
        setMentionLoaded(true);
      })
      .catch(() => {
        if (seq === mentionSeqRef.current) setMention((m) => ({ ...m, open: false }));
      })
      .finally(() => {
        if (seq === mentionSeqRef.current) setMentionLoading(false);
      });
  }, [mention.open, mentionLoaded, mentionLoading]);

  /** 选中候选：把 @片段 替换为 `路径 `（占位插入，路径中的 @/空格风险由过滤端点保证不存在） */
  const applyMention = useCallback((path: string) => {
    const after = text.slice(mention.start).replace(/@[^\s@]*/, "");
    const next = text.slice(0, mention.start) + path + " " + after.replace(/^ /, "");
    setText(next);
    if (sessionId) useExm.getState().setDraft(sessionId, next);
    setMention({ open: false, query: "", start: 0 });
    setMentionIdx(0);
    // 焦点回输入框（弹层点击会抢焦点）
    requestAnimationFrame(() => {
      const el = document.querySelector<HTMLTextAreaElement>("textarea.composer-textarea, .composer-textarea textarea");
      el?.focus();
      const pos = mention.start + path.length + 1;
      el?.setSelectionRange(pos, pos);
    });
  }, [mention, sessionId, text]);

  /** 提及弹层键盘导航（textarea onKeyDown 转发）：↑↓ 移动、Enter/Tab 选中、Esc 关闭。
   *  返回 true = 已接管该键，宿主不得再触发发送。 */
  const onMentionKey = useCallback(
    (e: React.KeyboardEvent<HTMLTextAreaElement>): boolean => {
      if (!mention.open) return false;
      const cands = mentionCandidates(mentionNodes, mention.query);
      if (e.key === "ArrowDown") {
        e.preventDefault();
        setMentionIdx((i) => Math.max(0, Math.min(i + 1, cands.length - 1)));
        return true;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        setMentionIdx((i) => Math.max(i - 1, 0));
        return true;
      }
      if (e.key === "Enter" || e.key === "Tab") {
        e.preventDefault();
        const c = cands[mentionIdx];
        if (c) applyMention(c.path);
        return true;
      }
      if (e.key === "Escape") {
        e.preventDefault();
        setMention((m) => ({ ...m, open: false }));
        return true;
      }
      return false;
    },
    [mention, mentionNodes, mentionIdx, applyMention],
  );

  const boundSession = selectedSession ?? (sessionId ? sessions.find((session) => session.id === sessionId) : null);
  const isPeer = boundSession?.groupType === "peer";
  // 会话绑定是资源事实源；它必须先于侧栏默认值，避免选择 B 后把 A 的消息、模型
  // 或发送路径误认为已改绑。没有会话的极短初始化窗口才使用当前组作渲染兜底。
  const target = sessionTarget(boundSession?.groupId, groups, agents, operationDirectory)
    ?? { mode: operationTarget?.kind ?? "group", id: operationTarget?.id ?? activeGroup, name: operationTarget?.name ?? activeGroup };
  const currentModel = target.mode === "single"
    ? (agents.find((x) => x.identifier === target.id)?.modelHint ?? "")
    : (groups.find((g) => g.id === target.id)?.model ?? "");
  // 单智能体模式：交互主体 = 该个体，过程（工具/思考）与正文同源——
  // liveOrch 卡已聚合 thinking 与工具栏（runToolCalls），liveParts 若再建卡
  // 就是同一个体被拆成两张分裂卡（identifier 一大一小写两张头像）。过滤掉。
  const liveUnitEntries = Object.entries(liveParts).filter(
    ([agent, v]) => v.length > 0 && !(target.mode === "single" && agent === target.id),
  );
  const activeMeta = groups.find((g) => g.id === target.id);
  // 对话主体是会话所属组的主智能体，不是组的显示名；组名另行显示。
  const orchLabel = isPeer ? t("peer.peer") : target.mode === "single"
    ? (target.name ?? target.id)
    : agents.find((agent) => agent.identifier === activeMeta?.primary)?.name ?? activeMeta?.primary ?? t("chat.role.orchestrator");
  const activeProfile = profiles.find((p) => p.id === activeProfileId);
  const modelOptions = [
    {
      value: "",
      label: activeProfile?.model
        ? `${t("models.followGlobalShort")} · ${activeProfile.model}`
        : t("models.followGlobalShort"),
    },
    ...profiles.flatMap((p) => [
      ...(p.model ? [{ value: p.id, label: `${p.model} · ${p.name}` }] : []),
      ...p.models
        .filter((m) => m.model !== p.model)
        .map((m) => ({ value: `${p.id}/${m.model}`, label: `${m.model} · ${p.name}` })),
    ]),
  ];
  const changeModel = async (value: string) => {
    try {
      if (target.mode === "single") {
        await api.setAgentModel(target.id, value);
      } else {
        await api.setGroupModel(target.id, value);
      }
      await loadGroups();
      message.success(t("common.saved"));
    } catch (e) {
      message.error(t("common.saveFailed", { err: String(e).slice(0, 120) }));
    }
  };
  /** 会话归属的组名（列表副标题） */
  const groupNameOf = useCallback(
    (gid: string) => groups.find((g) => g.id === gid)?.name ?? gid,
    [groups],
  );

  /** 会话列表（按类型与关键字过滤） */
  const visibleSessions = useMemo(
    () =>
      sessions
        // 对话页 = 用户直接发起的会话（信息架构 2026-11）：通道流会话（channel:）
        // 与任务侧会话（job-* / 心跳巡检 / 派发子会话 sub:）不在这里——分别在
        // 「聊天」「任务」页，无输入框；对话页每条会话都可输入。
        .filter((s) => !s.title.startsWith("channel:") && !isTaskSideTitle(s.title))
        .filter(
          (s) =>
            !sessionFilter ||
            s.title.toLowerCase().includes(sessionFilter.toLowerCase()) ||
            (s.lastMessagePreview ?? "").toLowerCase().includes(sessionFilter.toLowerCase()) ||
            // 来源名（流显示名·发送者）一并可搜：「萝莉」「张三」都能命中
            (s.originLabel ?? "").toLowerCase().includes(sessionFilter.toLowerCase()),
        ),
    [sessions, sessionFilter],
  );

  /** 分组：置顶 / 今天 / 昨天 / 更早（置顶常驻列表头，不受时间分组沉底影响） */
  const sessionGroups = useMemo(() => {
    const startOfToday = new Date();
    startOfToday.setHours(0, 0, 0, 0);
    const startOfYesterday = new Date(startOfToday);
    startOfYesterday.setDate(startOfYesterday.getDate() - 1);
    type Bucket = { key: string; labelKey: string; items: typeof sessions };
    const buckets: Bucket[] = [
      { key: "pinned", labelKey: "chat.groupPinned", items: [] },
      { key: "today", labelKey: "chat.groupToday", items: [] },
      { key: "yesterday", labelKey: "chat.groupYesterday", items: [] },
      { key: "earlier", labelKey: "chat.groupEarlier", items: [] },
    ];
    for (const s of visibleSessions) {
      if (s.pinned) {
        buckets[0].items.push(s);
        continue;
      }
      const ts = new Date(s.lastActiveAt ?? s.updatedAt ?? s.createdAt).getTime();
      const bucket = Number.isNaN(ts)
        ? buckets[3]
        : ts >= startOfToday.getTime()
          ? buckets[1]
          : ts >= startOfYesterday.getTime()
            ? buckets[2]
            : buckets[3];
      bucket.items.push(s);
    }
    return buckets.filter((b) => b.items.length > 0);
  }, [visibleSessions]);

  // 桌面端选中对齐（chat-ergonomics）：store 全局会话若是通道/任务会话（如刚在
  // 「聊天」页打开过通道流）——本页列表永远不含它，对齐为左栏最近会话，右栏
  // 不残留无输入语义的会话。只按类型判定、不按过滤后列表判定：左栏搜索临时
  // 滤掉当前会话时不得抢走用户上下文。窄屏跳过：列表页是主视觉。
  useEffect(() => {
    if (narrow || !sessionId) return;
    const raw = sessions.find((s) => s.id === sessionId);
    if (!raw) return; // 全表未及（新会话竞态）——不动
    if (!raw.title.startsWith("channel:") && !isTaskSideTitle(raw.title)) return;
    if (visibleSessions.length > 0) void selectSession(visibleSessions[0].id);
  }, [narrow, sessionId, sessions, visibleSessions, selectSession]);

  // ---- 会话历史管控（组 9.5）：撤销 / 编辑重发 / 分叉 ----
  const [editing, setEditing] = useState<{ turn: number; text: string } | null>(null);
  const [historyBusy, setHistoryBusy] = useState(false);

  const refreshSession = async () => {
    if (sessionId) await selectSession(sessionId);
  };

  const doUndo = async (turn: number) => {
    if (!sessionId) return;
    setHistoryBusy(true);
    try {
      const info = await api.undoSession(sessionId, turn - 1, true);
      message.success(t("chat.turn.undoDone", { n: String(info.archived) }));
      await refreshSession();
    } catch (e) {
      message.error(t("chat.turn.failed", { err: String(e) }));
    } finally {
      setHistoryBusy(false);
    }
  };

  const openEdit = (turn: number) => {
    // 原文 = 该轮的用户消息文本（本轮内第一条 user 陈述拼接）
    let n = 0;
    const msg = messages.find((m) => {
      if (m.role === "user") n += 1;
      return n === turn;
    });
    setEditing({ turn, text: msg ? msg.statements.map((s) => s.text).join("\n") : "" });
  };

  const exportSession = async (id: string, title: string, format: "markdown" | "json") => {
    try {
      const response = await fetch(`${serverBase()}/api/sessions/${id}/export?format=${format}`, { headers: authHeaders() });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const url = URL.createObjectURL(await response.blob());
      const anchor = document.createElement("a");
      anchor.href = url;
      anchor.download = `${title.replace(/[\\/:*?"<>|]/g, "_") || "session"}-${new Date().toISOString().slice(0, 10)}.${format === "json" ? "json" : "md"}`;
      anchor.click();
      window.setTimeout(() => URL.revokeObjectURL(url), 1000);
      message.success(t("chat.exportDone"));
    } catch (error) {
      message.error(t("chat.exportFailed", { err: String(error) }));
    }
  };

  const archiveSession = async (id: string, title: string) => {
    try {
      await api.batchSessions("archive", [id]);
      message.success(t("sessions.archivedOne", { name: title }));
      if (id === sessionId) {
        const next = visibleSessions.find((session) => session.id !== id);
        if (next) await selectSession(next.id);
        else useExm.getState().clearSession();
      }
      window.dispatchEvent(new Event("exm:flows-refresh"));
    } catch (error) {
      message.error(t("sessions.batchFailed", { err: String(error) }));
    }
  };

  const deleteSession = (id: string, title: string) => {
    Modal.confirm({
      title: t("common.confirmDelete", { name: title }),
      content: t("sessions.deleteConfirmBody"),
      okButtonProps: { danger: true, disabled: id === sessionId && running },
      onOk: async () => {
        try {
          await api.deleteSession(id);
          useExm.setState((state) => ({ sessions: state.sessions.filter((session) => session.id !== id) }));
          if (id === sessionId) {
            const next = visibleSessions.find((session) => session.id !== id);
            if (next) await selectSession(next.id);
            else useExm.getState().clearSession();
          }
          message.success(t("sessions.deletedOne", { name: title }));
          window.dispatchEvent(new Event("exm:flows-refresh"));
        } catch (error) {
          // 原请求失败保留原资源/草稿；static Modal结束旧确认，不泄漏未处理拒绝或自动重放。
          message.error(t("common.saveFailed", { err: `${id} · ${String(error)}` }));
        }
      },
    });
  };

  const doEdit = async () => {
    if (!sessionId || !editing) return;
    setHistoryBusy(true);
    try {
      await api.editSession(sessionId, editing.turn, editing.text);
      message.success(t("chat.turn.resent"));
      setEditing(null);
      await refreshSession();
    } catch (e) {
      message.error(t("chat.turn.failed", { err: String(e) }));
    } finally {
      setHistoryBusy(false);
    }
  };

  const doFork = async (turn: number) => {
    if (!sessionId) return;
    setHistoryBusy(true);
    try {
      const fork = await api.forkSession(sessionId, turn);
      useExm.setState({ sessions: [{ id: fork.id, title: fork.title } as never, ...useExm.getState().sessions] });
      message.success(t("chat.turn.forkDone"));
      await selectSession(fork.id);
    } catch (e) {
      message.error(t("chat.turn.failed", { err: String(e) }));
    } finally {
      setHistoryBusy(false);
    }
  };

  // 消息 → 轮次映射：用户消息序号即轮次（1 起）
  let userTurn = 0;
  const renderMessages = messages.map((m) => {
    if (m.role !== "user") return { m, turn: undefined as number | undefined };
    userTurn += 1;
    return { m, turn: userTurn };
  });

  const rail = (
      <aside className="chat-rail">
        {/* 列表页标题栏（窄屏显示）：标题 + 会话计数 */}
        <div className="rail-head">
          <span className="rail-head-title">{t("chat.sessions")}</span>
          <span className="rail-head-count">{visibleSessions.length}</span>
        </div>
        <div className="rail-section">
          <ScopeBadge source="default" value={operationTarget ? `${operationTarget.name} · ${operationTarget.kind}:${operationTarget.id}` : t("operation.none")} />
          <ReadState loading={operationScope.loading} hasData={operationScope.hasData} error={operationScope.error} onRetry={() => void refreshOperationScope()} />
          <div className="page-toolbar operation-session-actions">
            <Button aria-label={t("operation.openSession")} size="small" disabled={!canOpenTarget} loading={openingTarget} onClick={() => void openTarget(false)}>{t("operation.openSession")}</Button>
            <Button aria-label={t("operation.newSession")} size="small" icon={<PlusOutlined />} disabled={!canOpenTarget} loading={openingTarget} onClick={() => void openTarget(true)}>{t("operation.newSession")}</Button>
          </div>
          {/* 这里展示资源事实，不再复制侧栏的操作默认选择器。 */}
          <div className="rail-target-row">
            <div className="rail-label">
              <span className="rail-no">01</span> {t("chat.sessions")} <span className="rail-label-en">[SESSION]</span>
            </div>
            {target.mode === "single" ? (
              <div className="rail-hint">{t("operation.single")} · <span className="mono">{target.id}</span></div>
            ) : (
              activeMeta && (
                <div className="rail-hint">{t("chat.primary")}：<span className="mono">{activeMeta.primary ?? t("chat.unset")}</span></div>
              )
            )}
          </div>
          <div
            className="chat-session-binding"
            data-scope="session-binding"
            role="status"
             aria-label={boundSession ? `${t("chat.sessions")} ${t("chat.target")}: ${target.name ?? target.id}` : t("scope.noSession")}
             title={boundSession ? `${target.name ?? target.id} · ${target.mode}:${target.id}` : t("scope.noSession")}
          >
            <span className="chat-session-binding-name">{boundSession ? target.name ?? target.id : t("scope.noSession")}</span>
            {boundSession && <span className="mono chat-session-binding-id">{target.mode}:{target.id}</span>}
          </div>
        </div>
        {/* 聊天流（chat flow）：外部 IM 的对话单元——一个群/私聊一条流，点流跳到绑定会话 */}
        {/* 聊天流已迁「聊天」页（信息架构 2026-11：对话页只留用户直连会话） */}
        <div className="rail-section grow">
          {/* 工具条：搜索 + 类型过滤（同行紧凑排布，见样式表） */}
          <div className="rail-toolbar">
            <Input
              size="small"
              allowClear
              prefix={<SearchOutlined className="rail-search-icon" />}
              placeholder={t("chat.searchSessions")}
              className="session-search"
              value={sessionFilter}
              onChange={(e) => setSessionFilter(e.target.value)}
            />
            {/* 会话管理入口：管理能力留在对话上下文内，不再跳独立页面 */}
            <Button
              size="small"
              type="text"
              className="session-manage-btn"
              icon={<UnorderedListOutlined />}
              title={t("chat.manageSessions")}
              aria-label={t("chat.manageSessions")}
              onClick={() => setSessionManagerOpen(true)}
            />
          </div>
          <div className="session-list">
            {sessions.length === 0 && !sessionsLoaded && <SkeletonList rows={6} />}
            {sessionGroups.map((g, gi) => (
              <section className="session-group" key={g.key}>
                <header className="session-group-head">
                  <span className="session-group-left">
                    <span className="session-group-label">{t(g.labelKey)}</span>
                    <span className="session-group-count">{g.items.length}</span>
                  </span>
                  {/* 新建入口跟着第一段走：省一整行控制条，也符合移动端列表的惯例 */}
                  {gi === 0 && (
                    <span className="session-group-actions">
                      {/* 全部已读：有未读才亮（无未读时不占视觉噪音） */}
                      {Object.keys(unreadCounts).length > 0 && (
                        <Button
                          type="text"
                          size="small"
                          className="rail-mark-read"
                          onClick={() => markAllRead()}
                        >
                          {t("chat.markAllRead")}
                        </Button>
                      )}
                      <Button
                        type="text"
                        size="small"
                        icon={<PlusOutlined />}
                        className="rail-new-session"
                        disabled={!canOpenTarget}
                        loading={openingTarget}
                        onClick={() => void openTarget(true)}
                      >
                        {t("session.new")}
                      </Button>
                    </span>
                  )}
                </header>
                {g.items.map((s) => (
                  <div
                    key={s.id}
                     className={`session-row ${s.id === sessionId ? "active" : ""}`}
                     role="button"
                     tabIndex={0}
                     onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); void selectSession(s.id).catch((error) => message.error(String(error))); if (narrow) setScreen("thread"); } }}
                    onClick={() => {
                       void selectSession(s.id).catch((error) => message.error(String(error)));
                      if (narrow) setScreen("thread"); // 竖屏：点会话才进入该会话页
                    }}
                  >
                    <span className="session-bar" />
                    {/* 未读圆点：切走期间该会话有新末条（后台回复/通道消息） */}
                    {(unreadCounts[s.id] ?? 0) > 0 && (
                      <span className="session-unread" aria-label={`${unreadCounts[s.id]} ${t("chat.unread")}`}>
                        {unreadCounts[s.id] > 9 ? "9+" : unreadCounts[s.id]}
                      </span>
                    )}
                    {/* 头像承载「会话类型」而非组名首字母：副标题已经写了组名，
                     * 首字母与之一一对应（整组同字母）＝零信息；类型恰好是列表里可筛的维度。 */}
                    {(() => {
                      const isChannel = s.title.startsWith("channel:");
                      const isSub = s.title.startsWith("sub:");
                      const subAgent = isSub ? s.title.split(":")[1] : "";
                      const kind = isChannel ? "channel" : isSub ? "sub" : "normal";
                      // 通道会话主显来源名（流显示名·发送者标签，如「萝莉领主二群·张三」），
                      // 裸 QQ 号降为次要信息——满屏裸号无法辨认是哪个群/谁（可用性修复）。
                      // 旧网关无 originLabel 时回落 title 截前缀（原行为）。
                      const channelLabel =
                        s.originLabel ||
                        (isChannel ? s.title.replace(/^channel:[^:]+:/, "") : "");
                      return (
                        <>
                          <span className={`session-avatar kind-${kind}`} aria-hidden="true">
                            {isChannel ? <CloudUploadOutlined /> : isSub ? <TeamOutlined /> : <MessageOutlined />}
                          </span>
                          <span className="session-main">
                            <span className="session-title">
                              {isChannel
                                ? channelLabel
                                : isSub
                                  ? s.title.replace(/^sub:[^:]+:/, "")
                                  : s.title}
                            </span>
                            {/* 副标题 = 末条消息预览（信息量大于组名：组几乎全列表同名）；
                                预览缺省回落——通道会话用发送者标签（originLabel 的 · 后段），
                                其余回落组名（新会话还没有消息） */}
                            <span className="session-sub">
                              {isSub && !s.lastMessagePreview
                                ? `@${subAgent} · ${t("chat.subSession")}`
                                : s.lastMessagePreview ||
                                  (isChannel
                                    ? channelLabel.split("·").pop()?.trim() || groupNameOf(s.groupId)
                                    : groupNameOf(s.groupId))}
                            </span>
                          </span>
                          {/* 置顶标识：标题右侧小图钉（与「⋮」菜单的 pin 开关呼应） */}
                          {s.pinned && <PushpinOutlined className="session-pin" aria-label={t("chat.groupPinned")} />}
                        </>
                      );
                    })()}
                     {/* 操作收进「⋮」菜单：切换与管理在同一会话上下文完成 */}
                    <span className="session-ops" onClick={(e) => e.stopPropagation()}>
                      <Dropdown
                        trigger={["click"]}
                        menu={{
                          items: [
                            { key: "rename", icon: <EditOutlined />, label: t("common.rename") },
                            {
                              key: "pin",
                              icon: <PushpinOutlined />,
                              label: s.pinned ? t("chat.unpin") : t("chat.pin"),
                            },
                            { key: "export", icon: <ExportOutlined />, label: t("chat.export") },
                            { key: "archive", icon: <InboxOutlined />, label: t("sessions.archiveOne"), disabled: s.id === sessionId && running },
                            { key: "delete", icon: <DeleteOutlined />, label: t("chat.delete"), danger: true, disabled: s.id === sessionId && running },
                            { type: "divider" },
                            { key: "manage", icon: <UnorderedListOutlined />, label: t("chat.manageSessions") },
                          ],
                          onClick: ({ key, domEvent }) => {
                            domEvent.stopPropagation();
                            if (key === "rename") setRenaming({ id: s.id, title: s.title });
                            else if (key === "pin") void toggleSessionPin(s.id, !s.pinned);
                            else if (key === "export") void exportSession(s.id, s.title, "markdown");
                            else if (key === "archive") void archiveSession(s.id, s.title);
                            else if (key === "delete") deleteSession(s.id, s.title);
                            else if (key === "manage") setSessionManagerOpen(true);
                          },
                        }}
                      >
                        <Button
                          size="small"
                          type="text"
                          className="session-more"
                          icon={<MoreOutlined />}
                          aria-label={t("chat.moreOps")}
                          onClick={(e) => e.stopPropagation()}
                        />
                      </Dropdown>
                    </span>
                    <span className="session-time">{relativeTime(s.lastActiveAt ?? s.createdAt)}</span>
                  </div>
                ))}
              </section>
            ))}
            {visibleSessions.length === 0 && (
              <div className="rail-empty">
                <p className="dim">{sessionFilter ? t("chat.noMatch") : t("chat.noSessions")}</p>
                {!sessionFilter && (
                  <Button
                    type="primary"
                    icon={<PlusOutlined />}
                    disabled={!canOpenTarget}
                    loading={openingTarget}
                    onClick={() => void openTarget(true)}
                  >
                    {t("session.new")}
                  </Button>
                )}
              </div>
            )}
          </div>
        </div>
      </aside>
  );

  return (
    <div className={`chat-shell screen-${screen}`} data-screen={screen}>
      {/* 左栏 = 移动端「会话列表页」，桌面端是常驻侧栏（见 styles.css 的屏幕切换） */}
      {narrow ? rail : subbarSlot ? createPortal(rail, subbarSlot) : null}

      {/* 右侧：消息流 + 输入 */}
      <div className="chat-wrap">
        <div className="console-bar">
          <span className="console-title">{t("nav.chat")}</span>
          <span className="page-en console-en">CHAT</span>
          <span className="console-sep" />
          <span className="readout console-session-scope" data-scope="session-binding" title={boundSession ? `${target.name ?? target.id} · ${target.mode}:${target.id}` : t("scope.noSession")}>
            <span className="k">{t("chat.sessions")}</span>
            <span className="v">{boundSession ? target.name ?? target.id : t("scope.noSession")}</span>
            {boundSession && <span className="mono console-session-scope-id">{target.mode}:{target.id}</span>}
          </span>
          <span className="readout console-mode"><span className="k">MODE</span> <span className="v">{!boundSession ? "NONE" : target.mode === "single" ? "SOLO" : "GROUP"}</span></span>
          <span className="readout console-state"><span className="k">STATE</span> <span className={`v${running ? " v-live" : ""}`}>{running ? "RUNNING" : "IDLE"}</span></span>
          {usage && (
            <span className="readout console-usage">
              <span className="k">TOKENS</span>
              {/* 字符进度条：比数字更直观地表达「还剩多少预算」；实测用量不带 ~ 前缀 */}
              <AsciiMeter value={usage.estimate} total={usage.unlimited ? 0 : usage.budget} cells={14} />
              <span className="v">{usage.measured ? usage.estimate : `~${usage.estimate}`}</span>
            </span>
          )}
          <div className="console-actions">
            {/* 竖屏：返回会话列表页；会话工具入口在连接指示灯前保持相邻。 */}
            {narrow && (
              <button className="rail-back" onClick={() => setScreen("list")} aria-label={t("chat.sessions")}>
                <ArrowLeftOutlined />
                <span className="rail-back-label">{t("chat.sessionsShort")}</span>
              </button>
            )}
            <Button className="agent-work-trigger" size="small" type="text" icon={<DeploymentUnitOutlined />} disabled={!sessionId}
              aria-label={t("agentWork.open" as never)} title={t("agentWork.open" as never)} onClick={() => setAgentWorkOpen(true)} />
            <Badge count={sessionApprovals.length} size="small">
              <Button className="session-approvals-trigger" size="small" type="text" icon={<BellOutlined />} disabled={!sessionId}
                aria-label={t("chat.approvalsOpen")} title={t("chat.approvalsOpen")} onClick={() => setApprovalsOpen(true)} />
            </Badge>
            <span className={`status-led ${wsConnected ? "ok" : "bad"}`} />
          </div>
        </div>
        <ReadState loading={sessionLoading} hasData={Boolean(selectedSession)} error={sessionError} />
        {!wsConnected && <Alert type="warning" title={t("chat.wsDown")} showIcon className="ws-alert app-banner" />}
        {boundSession && !isSubSession && !sessionLoading && <ContextPruningPanel key={`pruning:${boundSession.id}:${boundSession.workspace}:${sessionSelectionRevision}`} api={contextPruningApi}
          sessionId={boundSession.id} workspace={boundSession.workspace ?? ""} refreshVersion={contextPruningVersion} connected={wsConnected} t={t} />}
        {boundSession && !isSubSession && !sessionLoading && <InstructionMemoryPanel key={`instructions:${boundSession.id}:${boundSession.workspace}:${sessionSelectionRevision}`} api={instructionsApi}
          sessionId={boundSession.id} workspace={boundSession.workspace ?? ""} refreshVersion={instructionMemoryVersion} connected={wsConnected} t={t} />}
        {boundSession && !isSubSession && <MediaDeliveryPanel api={mediaApi} sessionId={boundSession.id}
          workspace={boundSession.workspace ?? ""} refreshVersion={mediaVersion} connected={wsConnected} t={t} />}
        {isPeer && boundSession && !isSubSession && !sessionLoading && <PeerBoard key={`${boundSession.id}:${boundSession.workspace}:${sessionSelectionRevision}`} api={peerApi}
          sessionId={boundSession.id} groupId={boundSession.groupId} workspace={boundSession.workspace ?? ""} approvals={approvals} refreshVersion={peerVersion} connected={wsConnected}
          onEvidence={(id) => void selectSession(id, { rootId: boundSession.id, groupId: boundSession.groupId, workspace: boundSession.workspace ?? "" })
            .catch((error: unknown) => message.error(String(error)))} t={t} />}
        {/* 计划模式（plan-mode-tools）：模式决定权归 agent——用户对话中要求先计划、
            或 agent 判断任务复杂/高风险时自行切换（plan__mode 工具）。
            UI 只呈现状态徽标（plan.mode 事件实时刷新），不再提供硬开关；
            计划批准后自动回放执行并回执行模式，全程无需手动切换 */}
        <div className="plan-mode-bar">
          {/* 工作流关联徽标条（capability-parity 4.6）：goal/spec/plan 三层同源
              只读呈现——写操作走 CLI（exm goal/spec/plan）或聊天命令（/goal /spec
              /plan），WebUI 不承担第二事实源；workflow.* 事件失效后自动刷新 */}
          {workflow?.goal && (
            <span className={`wf-badge wf-goal-${workflow.goal.status}`} title={t("workflow.goalHint", { objective: workflow.goal.objective })}>
              🎯 {t("workflow.goalBadge", {
                status: t(`workflow.goalStatus.${workflow.goal.status}`),
                revision: String(workflow.goal.revision),
              })}
            </span>
          )}
          {workflow?.spec && (
            <span className="wf-badge wf-spec" title={t("workflow.specHint", { objective: workflow.spec.objective })}>
              📄 {t("workflow.specBadge", {
                revision: String(workflow.spec.revision),
                linked: workflow.spec.goalId ? t("workflow.linked") : t("workflow.unlinked"),
              })}
            </span>
          )}
          {workflow?.plan.mode === "plan" && (
            <span className="plan-mode-hint" title={t("plan.modeHint")}>
              📋 {t("plan.modePlan")}
            </span>
          )}
          {/* 任务清单进度（spec agent-todo）：todo.updated 实时刷新 */}
          {todo && todo.count > 0 && (
            <span className={`todo-progress${todo.allDone ? " todo-all-done" : ""}`}>
              <span className="todo-progress-label">📋 {t("todo.progress", { done: String(todo.doneCount), total: String(todo.count) })}</span>
              <span className="todo-bar">
                <span
                  className="todo-bar-fill"
                  style={{ width: `${Math.round((todo.doneCount / todo.count) * 100)}%` }}
                />
              </span>
            </span>
          )}
        </div>
        {todo && todo.count > 0 && (
          <div className="todo-strip">
            {todo.items.map((it) => (
              <span key={it.id} className={`todo-chip todo-${it.status}`}>
                {it.status === "done" ? "✅" : it.status === "in_progress" ? "🔄" : "⬜"} {it.content}
              </span>
            ))}
          </div>
        )}
        {/* 任务队列（capability-parity 3.5 六态呈现）：queued/running 实时状态条 +
            blocked/pending_recovery 异常态提示（done/failed/cancelled 收束后不常驻） */}
        {taskQueue && (taskQueue.running > 0 || taskQueue.queued > 0) && (
          <div className="tq-strip">
            {taskQueue.items
              .filter((it) => it.status === "queued" || it.status === "running" || it.status === "blocked" || it.status === "pending_recovery")
              .map((it) => (
                <span key={it.id} className={`tq-chip tq-${it.status}`} title={it.note || undefined}>
                  {it.status === "running" ? "⚙️" : it.status === "blocked" ? "⛔" : it.status === "pending_recovery" ? "🛟" : "⏳"}
                  {it.runMode === "parallel" ? "[并行]" : it.source === "webui" || it.source === "chat" || it.source === "cli" ? `[队列]` : "[队列]"} {it.task.length > 40 ? `${it.task.slice(0, 40)}…` : it.task}
                </span>
              ))}
          </div>
        )}
        {plan && (plan.items.length > 0 || planPending) && (
          <PlanCard
            info={plan}
            applied={planApplied}
            pending={planPending}
            onApprove={() => void decidePlan("approve")}
            onReject={() => void decidePlan("reject")}
          />
        )}
        {/* 会话编排图内嵌卡（graph-inline）：当前会话有图时置顶——运行中任务的
            节点状态/依赖一目了然，不必跳「编排」页；折叠态只留一行摘要 */}
        {graph?.nodes?.length ? (
          <div className="dag-inline">
            <button className="dag-inline-head" onClick={() => setDagOpen((v) => !v)}>
              <ApartmentOutlined />
              <span>{t("dag.inlineTitle")}</span>
              <span className="dag-inline-meta">
                {graph.nodes.length} · {t("dag.inlineRunning", { n: String(graph.nodes.filter((n) => ["running", "dispatched", "syncing"].includes(n.status)).length) })}
              </span>
              <span className="dag-inline-caret">{dagOpen ? "▾" : "▸"}</span>
            </button>
            {dagOpen && <TaskGraphDag graph={graph} />}
          </div>
        ) : null}
        {/* 上下文来源卡（capability-parity 6.3）：文件/记忆/检索/技能四类来源的
            状态、禁用位与缺失原因。事实源只有 Core——清单整表向 Core 取，
            停用/恢复/重读打同一治理接口；通道 /context 与 CLI exm context 同源 */}
        <ContextSourcesCard
          sources={contextSources ?? []}
          gaps={contextGaps}
          loading={contextSources === null}
          onDisable={onContextDisable}
          onEnable={onContextEnable}
          onRefresh={(key) => void onContextRefresh(key)}
        />
        <SuperAgentStatus halt={superHalt} sessionId={sessionId} running={running} t={t} />
        <ChatMessages
          renderMessages={renderMessages}
          running={running}
          target={target}
          orchLabel={orchLabel}
          activeMeta={activeMeta}
          activeGroup={activeGroup}
          wsConnected={wsConnected}
          liveOrch={liveOrch}
          liveThinking={liveThinking}
          liveUnitEntries={liveUnitEntries}
          timeline={timeline}
          timelineSession={timelineSession}
          runToolCalls={runToolCalls}
          runProgress={runProgress}
          terminalJobs={terminalJobs}
          spawns={spawns}
          onClearSpawns={clearSpawns}
          approvals={sessionApprovals}
          sessionId={sessionId}
          showBottomBtn={showBottomBtn}
          bottomRef={bottomRef}
          onScrollBottom={() => {
            stickRef.current = true;
            bottomRef.current?.scrollIntoView({ behavior: "smooth" });
          }}
          onOpenEdit={openEdit}
          onUndo={doUndo}
          onFork={doFork}
          onDecideApproval={(id, ok, scope) => void decideApproval(id, ok, scope)}
          onOpenSubSession={(id) => void selectSession(id)}
          t={t}
          TurnOps={TurnOps}
          TimelineRows={TimelineRows}
        />

        {isPeer && boundSession && !isSubSession && <PeerStartSelector key={boundSession.id} agents={agents}
          value={peerChoice?.session === boundSession.id ? peerChoice.options : undefined}
          onChange={(options) => setPeerChoice({ session: boundSession.id, options })} disabled={running || sessionLoading} t={t} />}
        <ChatComposer
          peerMode={isPeer}
          mention={mention}
          mentionNodes={mentionNodes}
          mentionLoading={mentionLoading}
          mentionIdx={mentionIdx}
          setMentionIdx={setMentionIdx}
          applyMention={applyMention}
          images={images}
          removeImage={removeImage}
          text={text}
          setText={setText}
          detectMention={detectMention}
          onBlurMention={() => {
            // 延迟关闭：给 onMouseDown 选中留出事件窗口
            setTimeout(() => setMention((m) => ({ ...m, open: false })), 150);
          }}
          onMentionKey={onMentionKey}
          sessionId={sessionId}
          setDraft={(sid, txt) => useExm.getState().setDraft(sid, txt)}
          messages={messages}
          recallIdxRef={recallIdxRef}
          isSubSession={isSubSession}
          running={running}
          doSend={doSend}
          addImage={addImage}
          currentModel={currentModel}
          changeModel={(v) => void changeModel(v)}
          modelOptions={modelOptions}
          profiles={profiles}
          t={t}
        />
        {renaming && (
          <Modal
            open
            title={t("chat.renameTitle")}
            onCancel={() => setRenaming(null)}
            onOk={async () => {
              if (!renaming.title.trim()) return;
              await api.renameSession(renaming.id, renaming.title);
              const store = useExm.getState();
              useExm.setState({ sessions: store.sessions.map((s) => s.id === renaming.id ? { ...s, title: renaming.title } : s) });
              setRenaming(null);
            }}
            okText={t("common.rename")}
          >
            <Input
              value={renaming.title}
              onChange={(e) => setRenaming({ ...renaming, title: e.target.value })}
              placeholder={t("chat.newTitle")}
            />
          </Modal>
        )}
        {sessionManagerOpen && <SessionManagementDrawer open onClose={() => setSessionManagerOpen(false)} />}
        {approvalsOpen && sessionId && <SessionApprovalsDrawer key={sessionId} sessionId={sessionId}
          sessionTitle={selectedSession?.title ?? sessions.find((session) => session.id === sessionId)?.title ?? ""}
          onClose={() => setApprovalsOpen(false)} />}
        {agentWorkOpen && <AgentWorkDrawer open onClose={() => setAgentWorkOpen(false)} sessionId={sessionId}
          sessionTitle={sessions.find((session) => session.id === sessionId)?.title ?? ""} running={running} graph={graph}
          liveParts={liveParts} toolCalls={runToolCalls} messages={messages} timeline={timeline} agents={agents} targetLabel={orchLabel} />}
        {editing && (
          <Modal
            open
            title={t("chat.turn.editTitle", { turn: String(editing.turn) })}
            onCancel={() => setEditing(null)}
            onOk={() => void doEdit()}
            okText={t("chat.turn.resend")}
            confirmLoading={historyBusy}
          >
            <Alert
              type="warning"
              showIcon
              title={t("chat.turn.editWarn")}
              className="edit-warn"
            />
            <Input.TextArea
              value={editing.text}
              onChange={(e) => setEditing({ ...editing, text: e.target.value })}
              autoSize={{ minRows: 3, maxRows: 10 }}
            />
          </Modal>
        )}
      </div>
    </div>
  );
}
