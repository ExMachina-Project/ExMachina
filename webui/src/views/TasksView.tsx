/** 任务页（TasksView，信息架构 2026-11）：系统自动会话的只读视图。
 *
 *  覆盖：定时任务会话（cron，标题 `job-<id>` 或任务自定义 session_title）、
 *  心跳巡检会话（`心跳巡检` / `心跳巡检-<个体>`）。这些会话由系统发起、
 *  无人工输入——页面只读呈现运行产物（无输入框），输入与配置在「自动化」页。
 *
 *  判定口径与 webui/src/session.ts 的 isAutoSessionTitle 一致（保守识别，
 *  cron 自定义标题与用户会话不可区分时归对话页——不影响使用）。
 */
import React, { useEffect, useMemo, useRef, useState } from "react";
import { Button, Empty, Input, Skeleton, Tag } from "antd";
import { ArrowLeftOutlined, ReloadOutlined, ThunderboltOutlined } from "@ant-design/icons";
import { api } from "../api";
import type { Session } from "../types";
import { useSessionMessages } from "../hooks/useSessionMessages";
import { relativeTime } from "../time";
import { useExm } from "../store";
import { useT } from "../i18n/core";
import { StatementList } from "../components/Statements";
import { useIsNarrow } from "../useIsNarrow";
import { createPortal } from "react-dom";
import { useSubbarSlot } from "../components/Subbar";
import { isAutoSessionTitle, isDispatchChildTitle } from "../session";
import { OperationFilter, useOperationFilter } from "../components/OperationFilter";
import { PageToolbar, ReadState, ScopeBadge, SessionConnectionState, SessionScope } from "../components/PageState";
import { SessionStopButton } from "../components/SessionStopButton";
import { useReadResource } from "../hooks/useReadResource";

export function TasksView(): React.ReactElement {
  const t = useT();
  const narrow = useIsNarrow();
  /** 桌面端：页面侧栏 portal 到二级侧边栏；窄屏仍在页内（单列切换） */
  const subbarSlot = useSubbarSlot();
  const selectSession = useExm((st) => st.selectSession);

  const [selected, setSelected] = useState<Session | null>(null);
  const railOnly = useRef(false);
  const selectionSequence = useRef(0);
  const [selectionError, setSelectionError] = useState<string | null>(null);
  useEffect(() => () => { ++selectionSequence.current; }, []);
  const { messages, hasData: msgHasData, loading: msgLoading, error: msgError, refresh: refreshMessages } = useSessionMessages(selected?.id, 5000);
  const running = useExm((state) => state.running);
  const activeId = useExm((state) => state.sessionId);
  const [search, setSearch] = useState("");
  const filter = useOperationFilter();
  const resource = useReadResource(`tasks:${filter.queryKey}`, () => api.listAllSessions(filter.binding), filter.enabled);
  const { loading, error, refresh: load } = resource;
  const sessions = useMemo(() => (resource.data ?? []).filter((session) => !session.archivedAt && (isAutoSessionTitle(session.title) || isDispatchChildTitle(session.title))), [resource.data]);
  /** 消息流容器：加载/新消息后滚到底（任务会话最新运行产物在底部） */
  const msgBoxRef = useRef<HTMLDivElement | null>(null);
  // 贴底跟随（与对话页同口径）：用户本来就贴底才跟随，中途上翻回看不抢滚动条
  const stickRef = useRef(true);
  useEffect(() => {
    stickRef.current = true;
    const el = msgBoxRef.current;
    if (!el) return;
    const onScroll = () => {
      stickRef.current = el.scrollHeight - el.scrollTop - el.clientHeight <= 80;
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => el.removeEventListener("scroll", onScroll);
  }, [selected?.id]);

  useEffect(() => {
    if (!resource.data) return;
    const cur = useExm.getState().sessionId;
    setSelected((prev) => railOnly.current ? null : prev ? sessions.find((session) => session.id === prev.id) ?? prev : sessions.find((session) => session.id === cur) ?? null);
  }, [resource.data, sessions]);

  useEffect(() => {
    const h = () => void load();
    window.addEventListener("exm:flows-refresh", h);
    return () => { window.removeEventListener("exm:flows-refresh", h); };
  }, [load]);

  /** 消息加载完成/更新 → 滚到底（盯运行进度默认关注最新；上翻回看时不抢滚动条） */
  // 定位语义与 FlowsView 相同：切任务后首次拿到非空列表瞬时定位，增量更新平滑跟随
  const anchoredRef = useRef<string | null>(null);
  useEffect(() => {
    const sid = selected?.id ?? null;
    if (sid && anchoredRef.current !== sid) {
      if (msgLoading || messages.length === 0) return;
      anchoredRef.current = sid;
      if (!stickRef.current) return;
      msgBoxRef.current?.scrollTo({ top: msgBoxRef.current.scrollHeight });
      return;
    }
    if (!stickRef.current) return;
    msgBoxRef.current?.scrollTo({ top: msgBoxRef.current.scrollHeight, behavior: "smooth" });
  }, [messages, msgLoading, selected?.id]);

  const openTask = (s: Session) => {
    const request = ++selectionSequence.current;
    railOnly.current = false;
    setSelectionError(null);
    setSelected(s);
    void selectSession(s.id).catch((error) => { if (request === selectionSequence.current) setSelectionError(String(error)); });
  };

  /** 活跃倒序（最近运行的任务在前） */
  const sorted = useMemo(
    () =>
      [...sessions].filter((item) => !search.trim() || `${item.title} ${item.id} ${item.lastMessagePreview ?? ""}`.toLocaleLowerCase().includes(search.trim().toLocaleLowerCase())).sort((a, b) =>
        (b.lastActiveAt ?? b.updatedAt ?? "").localeCompare(a.lastActiveAt ?? a.updatedAt ?? ""),
      ),
    [sessions, search],
  );

  const rail = (
      <aside className="flows-rail">
        <div className="flows-rail-head">
          <span className="flows-title">{t("nav.tasks")}</span>
          <Tag>{resource.hasData ? sorted.length : "—"}</Tag>
          <Button
            type="text"
            size="small"
            icon={<ReloadOutlined />}
            onClick={() => void load()}
            aria-label={t("common.refresh")}
          />
        </div>
        <PageToolbar><OperationFilter filter={filter} /><Input size="small" allowClear value={search} aria-label={t("common.search")} placeholder={t("common.search")} onChange={(event) => setSearch(event.target.value)} /></PageToolbar>
        <ScopeBadge source={filter.source} value={filter.binding ?? t(filter.enabled ? "scope.all" : "operation.none")} />
        <ReadState loading={loading} hasData={resource.hasData} error={error} onRetry={() => void load()} />
        <div className="flows-list">
          {loading && !resource.hasData && <Skeleton active paragraph={{ rows: 6 }} />}
          {filter.enabled && !loading && !error && sorted.length === 0 && (
            <Empty description={t(search.trim() || filter.selection !== "all" ? "ux.noResults" : "tasks.empty")} style={{ marginTop: 32 }} />
          )}
          {sorted.map((s) => {
            const active = selected?.id === s.id;
            return (
              <div
                key={s.id}
                className={`flow-item ${active ? "active" : ""}`}
                onClick={() => openTask(s)}
                role="button"
                tabIndex={0}
                aria-pressed={active}
                onKeyDown={(e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); openTask(s); } }}
              >
                <span className="flow-kind-icon group">
                  <ThunderboltOutlined />
                </span>
                <span className="flow-main">
                  <span className="flow-name" title={s.title}>{s.title}</span>
                  <span className="flow-preview" title={s.lastMessagePreview || s.title}>{s.lastMessagePreview || s.title}</span>
                </span>
                <span className="flow-side">
                  <span className="flow-time">{relativeTime(s.lastActiveAt ?? s.updatedAt)}</span>
                </span>
              </div>
            );
          })}
        </div>
      </aside>
  );

  return (
    <div className={`flows-shell tasks-shell ${narrow && selected ? "thread" : ""}`}>
      {narrow ? rail : subbarSlot ? createPortal(rail, subbarSlot) : null}
      <main className="flows-thread">
        {narrow && selected && (
          <Button
            className="flows-back"
            type="text"
            icon={<ArrowLeftOutlined />}
            onClick={() => { railOnly.current = true; ++selectionSequence.current; setSelectionError(null); setSelected(null); }}
          >
            {t("nav.tasks")}
          </Button>
        )}
        {!selected && !narrow && (
          <Empty description={t("tasks.pickOne")} style={{ marginTop: 120 }} />
        )}
        {selected && (
          <>
            <div className="flows-thread-head">
              <span className="flows-thread-name" title={selected.title}>{selected.title}</span>
              <span className="flows-thread-meta">{t("tasks.autoOnly")}</span>
              <SessionStopButton sessionId={selected.id} running={activeId === selected.id ? running : Boolean(selected.running)} />
            </div>
            <SessionScope session={selected} />
            <SessionConnectionState sessionId={selected.id} />
            <ReadState loading={false} hasData={false} error={selectionError} onRetry={() => openTask(selected)} />
            <ReadState loading={msgLoading} hasData={msgHasData} error={msgError} onRetry={() => void refreshMessages()} />
            <div className="flows-messages" ref={msgBoxRef}>
              {msgLoading && !msgHasData && <Skeleton active paragraph={{ rows: 4 }} />}
              {!msgLoading && !msgError && messages.length === 0 && (
                <Empty description={t("flows.noMessages")} style={{ marginTop: 80 }} />
              )}
              {messages.map((m) => (
                  <div key={m.id} className={`flows-msg ${m.role}`}>
                    <div className="flows-msg-head">
                      <span className="flows-msg-role">
                        {m.role === "user" ? t("tasks.trigger") : m.agentId || t("flows.fromAgent")}
                      </span>
                      <span className="flows-msg-time">{relativeTime(m.createdAt)}</span>
                    </div>
                    <StatementList statements={m.statements} plain />
                  </div>
                ))}
            </div>
            <div className="flows-readonly">{t("tasks.readonlyHint")}</div>
          </>
        )}
      </main>
    </div>
  );
}
