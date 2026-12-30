/** 事件活动页：会话事件溯源 + 实时调度时间线 */
import React, { useState } from "react";
import { Button, Card, Input, Select, Space, Tag } from "antd";
import { BrandEmpty } from "../components/BrandEmpty";
import { TimelineTag } from "../components/TimelineTag";
import { ReloadOutlined } from "@ant-design/icons";
import { api, type StoredEvent } from "../api";
import { PageHeader } from "../components/PageHeader";
import { useExm } from "../store";
import { useT } from "../i18n/core";
import { fullTime, relativeTime } from "../time";
import type { Session } from "../types";
import { OperationFilter, useOperationFilter } from "../components/OperationFilter";
import { PageToolbar, ReadState, ScopeBadge, SessionConnectionState, SessionScope } from "../components/PageState";
import { useReadResource } from "../hooks/useReadResource";

/** 事件行的语义分组类（配 .event-row.ev-* 的左缘色条） */
function eventGroup(kind: string): string {
  if (kind.startsWith("dispatch")) return "ev-dispatch";
  if (kind.startsWith("sync") || kind.startsWith("ledger")) return "ev-sync";
  if (kind.includes("arbitration")) return "ev-arbitration";
  if (kind.startsWith("run.error")) return "ev-error";
  if (kind.startsWith("tool.budget")) return "ev-error";
  if (kind.startsWith("memory")) return "ev-memory";
  if (kind.startsWith("run.finished")) return "ev-finished";
  return "";
}

/** 事件语义色：对齐资产行为 —— 灰阶为主、紫点缀（arbitration）、红仅报错误 */
function colorOf(kind: string): string {
  if (kind.startsWith("run.error") || kind.startsWith("tool.budget")) return "red";
  if (kind.includes("arbitration")) return "purple";
  return "default";
}

function describe(e: StoredEvent, t: ReturnType<typeof useT>): { tag: string; color: string; text: string } {
  const p = (e.payload ?? {}) as Record<string, unknown>;
  const inner = (p.payload ?? {}) as Record<string, unknown>;
  // 事件信封有两层：外层 type="event" 只是投递标记，真实事件名在 payload.type
  // （此前按 payload.kind 取，取不到 → 每一行都退化成「event / 内部事件」）。
  const kind = String(p.type ?? p.kind ?? e.type ?? e.kind ?? "event");
  let text: string;
  switch (kind) {
    case "model.selected":
      text = t("routing.selected", { agent: String(inner.agentId ?? ""), purpose: String(inner.purpose ?? "chat"),
        model: [inner.profile, inner.model].filter(Boolean).join("/"), reason: String(inner.reason || t("routing.manualReason")) });
      break;
    case "model.used":
      text = t("routing.used", { agent: String(inner.agentId ?? ""), model: [inner.profile, inner.model].filter(Boolean).join("/") });
      break;
    case "dispatch":
      text = t("activity.dispatch", {
        agent: String(p.agentIdentifier ?? ""),
        node: String(p.taskNodeId ?? p.nodeId ?? ""),
      });
      break;
    case "session.created":
      text = t("activity.sessionCreated");
      break;
    case "tool.budget":
      text = t("activity.toolBudget", {
        tool: String(p.tool ?? ""),
        reason: String(p.reason ?? ""),
      });
      break;
    default:
      if (Object.keys(inner).length === 0) {
        text = t("activity.innerEvent", { kind });
      } else {
        // 内层载荷挑可读字段拼摘要，JSON 直出会是一屏花括号
        const pick = (keys: string[]): string => {
          for (const k of keys) {
            const v = inner[k];
            if (v !== undefined && v !== null && v !== "") {
              return typeof v === "object" ? JSON.stringify(v).slice(0, 90) : String(v).slice(0, 90);
            }
          }
          return "";
        };
        text =
          pick(["delta", "summary", "message", "status", "nodeId", "taskNodeId", "agentIdentifier", "reason"]) ||
          Object.entries(inner)
            .slice(0, 3)
            .map(([k, v]) => `${k}=${typeof v === "object" ? "…" : String(v).slice(0, 40)}`)
            .join(" · ")
            .slice(0, 120);
      }
  }
  return { tag: kind, color: colorOf(kind), text };
}

export function ActivityView(): React.ReactElement {
  const t = useT();
  const [tab, setTab] = useState<"events" | "audit" | "dispatch">("events");
  return (
    <div className="pane-wrap scope-managed-page activity-pane">
      <PageHeader
        en="EVENTS"
        title={t("nav.events")}
        desc={t("activity.desc")}
        scope={<ScopeBadge source="instance">{t("activity.scopeHint")}</ScopeBadge>}
        actions={
          <Space wrap>
            <Button type={tab === "events" ? "primary" : "default"} size="small" onClick={() => setTab("events")}>
              {t("activity.tabEvents")}
            </Button>
            <Button type={tab === "audit" ? "primary" : "default"} size="small" onClick={() => setTab("audit")}>
              {t("activity.tabAudit")}
            </Button>
            <Button type={tab === "dispatch" ? "primary" : "default"} size="small" onClick={() => setTab("dispatch")}>
              {t("activity.tabDispatch")}
            </Button>
          </Space>
        }
      />
      <div className="pane-body">
        {tab === "events" ? <EventsPane /> : tab === "audit" ? <AuditPane /> : <DispatchPane />}
      </div>
    </div>
  );
}

/** 子代理派发审计（agent-budget-audit 3.4）：派发者/目标/摘要/耗时/token/结果；
 *  异常（失败、受阻）红标高亮。 */
function DispatchPane(): React.ReactElement {
  const t = useT();
  const resource = useReadResource("audit:dispatch", () => api.audit({ kind: "dispatch", limit: 300 }));
  const filters = useEventFilters();
  const items = (resource.data?.items ?? []).filter((item) => filters.matches(String(item.status ?? ""), String(item.createdAt ?? "")));

  return (
    <div className="pane-body">
      <ScopeBadge source="instance">{t("activity.dispatchHint")}</ScopeBadge>
      <PageToolbar><EventFilters filters={filters} /><Button aria-label={t("common.refresh")} icon={<ReloadOutlined />} onClick={() => void resource.refresh()}>{t("common.refresh")}</Button></PageToolbar>
      <ReadState loading={resource.loading} hasData={resource.hasData} error={resource.error} onRetry={() => void resource.refresh()} />
      {resource.hasData && <span className="dim" role="status">{t("common.total", { n: items.length })}</span>}
        {!items.length && !resource.loading && !resource.error && <BrandEmpty description={filters.active ? t("ux.noResults") : t("activity.dispatchEmpty")} />}
        {items.map((it, idx) => {
          const key = String(it.id ?? `${JSON.stringify(it)}:${idx}`);
          const ok = Boolean(it.ok);
          const abnormal = !ok || String(it.status ?? "") === "Blocked" || String(it.status ?? "") === "Failed";
          return (
            <Card key={key} size="small" className="hud" style={{ marginBottom: 6 }}>
              <div className="audit-row">
                <Tag color={abnormal ? "error" : "success"}>{String(it.status ?? "")}</Tag>
                <span className="mono">{String(it.agentId ?? "")}</span>
                <span className="dim">{String(it.summary ?? "")}</span>
                <span className="dim mono" style={{ marginLeft: "auto" }} title={fullTime(String(it.createdAt ?? ""))}>
                  {String(it.createdAt ?? "").replace("T", " ").slice(5, 16)} · {String(it.durationMs ?? 0)}ms · ↑{String(it.promptTokens ?? 0)} ↓{String(it.completionTokens ?? 0)}
                </span>
              </div>
              <details><summary>{t("read.details")}</summary><pre className="page-full-text" tabIndex={0}>{JSON.stringify(it, null, 2)}</pre></details>
            </Card>
          );
        })}
    </div>
  );
}

/** 工具审计视图（ops-visibility）：按个体/工具过滤的调用明细 */
function AuditPane(): React.ReactElement {
  const t = useT();
  const [agent, setAgent] = useState("");
  const [tool, setTool] = useState<string>("");
  const resource = useReadResource(`audit:tools:${JSON.stringify([agent, tool])}`, () => api.audit({ agent: agent || undefined, tool: tool || undefined, limit: 300 }));
  const filters = useEventFilters();
  const items = (resource.data?.items ?? []).filter((item) => filters.matches(String(item.tool ?? ""), String(item.createdAt ?? "")));

  return (
    <div className="pane-body">
      <ScopeBadge source="instance">{t("scope.instanceHint")}</ScopeBadge>
      <PageToolbar>
        <Input allowClear aria-label={t("activity.auditAgent")} placeholder={t("activity.auditAgent")} value={agent} onChange={(event) => setAgent(event.target.value)} />
        <Input allowClear aria-label={t("activity.auditTool")} placeholder={t("activity.auditTool")} value={tool} onChange={(event) => setTool(event.target.value)} />
        <EventFilters filters={filters} />
        <Button aria-label={t("common.refresh")} icon={<ReloadOutlined />} onClick={() => void resource.refresh()}>{t("common.refresh")}</Button>
      </PageToolbar>
      <ReadState loading={resource.loading} hasData={resource.hasData} error={resource.error} onRetry={() => void resource.refresh()} />
      {resource.hasData && <span className="dim" role="status">{t("common.total", { n: items.length })}</span>}
        {!items.length && !resource.loading && !resource.error && <BrandEmpty description={filters.active || agent || tool ? t("ux.noResults") : t("activity.auditEmpty")} />}
        {items.map((it, idx) => {
          const key = String(it.callId ?? it.id ?? `${JSON.stringify(it)}:${idx}`);
          return (
            <Card key={key} size="small" className="hud" style={{ marginBottom: 6 }}>
              <details><summary className="audit-row">
                <Tag color={it.ok ? "success" : "error"}>{String(it.ok ? "OK" : "ERR")}</Tag>
                <span className="mono">{String(it.tool ?? "")}</span>
                <span className="dim">{String(it.agentId ?? "")}</span>
                <span className="dim mono" style={{ marginLeft: "auto" }} title={fullTime(String(it.createdAt ?? ""))}>
                  {String(it.createdAt ?? "").replace("T", " ").slice(5, 16)} · {String(it.durationMs ?? 0)}ms
                </span>
              </summary>
                <div className="usage-body" style={{ borderTop: "1px dashed var(--line)", marginTop: 6 }}>
                  <div className="dim" style={{ marginBottom: 4 }}>{t("activity.auditArgs")}</div>
                  <pre className="usage-think" tabIndex={0}>{JSON.stringify(it.args ?? {}, null, 2)}</pre>
                  <div className="dim" style={{ margin: "6px 0 4px" }}>{t("activity.auditSummary")}</div>
                  <pre className="usage-think" tabIndex={0}>{String(it.summary ?? "")}</pre>
                </div>
              </details>
            </Card>
          );
        })}
    </div>
  );
}

/** 事件视图（原有会话事件溯源） */
function EventsPane(): React.ReactElement {
  const t = useT();
  const timelineItems = useExm((state) => state.timeline);
  const timelineSession = useExm((state) => state.timelineSession);
  const selected = useExm((state) => state.selectedSession);
  const timeline = timelineSession === selected?.id ? timelineItems : [];
  const [sid, setSid] = useState(() => selected?.id ?? "");
  const filter = useOperationFilter("all");
  const candidates = useReadResource(`event-sessions:${filter.queryKey}`, () => api.listAllSessions(filter.binding), filter.enabled);
  const source = useReadResource(`event-source:${sid}`, async () => {
    const session = await api.getSession(sid);
    if (session.id !== sid) throw new Error(t("operation.scopeMismatch"));
    return session;
  }, Boolean(sid));
  const resource = useReadResource(`session-events:${sid}`, async () => {
    const events = await api.sessionEvents(sid, 300);
    if (events.some((event) => event.sessionId && event.sessionId !== sid)) throw new Error(t("operation.scopeMismatch"));
    return events;
  }, Boolean(sid));
  const bound = source.data ?? (selected?.id === sid ? selected : null);
  const sessions: Session[] = bound && !(candidates.data ?? []).some((session) => session.id === bound.id) ? [bound, ...(candidates.data ?? [])] : candidates.data ?? [];
  const filters = useEventFilters();
  const events = (resource.data ?? []).filter((event) => filters.matches(describe(event, t).tag, event.createdAt ?? ""));

  return (
    // 内层不再重复页头：标题与说明由 ActivityView 外层的 PageHeader 统一承担，
    // 此处只留会话选择与刷新（此前同一段说明在一屏内出现两次）
    <div className="pane-body">
      <PageToolbar>
        <OperationFilter filter={filter} />
        <Select
          showSearch
          optionFilterProp="label"
          aria-label={t("activity.pickSession")}
          loading={candidates.loading}
          value={sid || undefined}
          placeholder={t("activity.pickSession")}
          onChange={(v) => setSid(v)}
          options={[
            ...sessions.map((s) => ({ value: s.id, label: `${s.title} · ${s.groupId} · ${s.id}` })),
            ...(sid && !sessions.some((session) => session.id === sid) ? [{ value: sid, label: sid }] : []),
          ]}
        />
        <Button aria-label={t("common.refresh")} icon={<ReloadOutlined />} disabled={!sid} onClick={() => { void resource.refresh(); void source.refresh(); void candidates.refresh(); }}>
          {t("common.refresh")}
        </Button>
      </PageToolbar>
      <PageToolbar><EventFilters filters={filters} /></PageToolbar>
      <ScopeBadge source={filter.source} value={filter.selection === "all" ? t("scope.all") : filter.binding ?? t("operation.none")} />
      <ScopeBadge source="bound" value={source.data ? `${source.data.title} · ${source.data.groupId} · ${sid}` : sid || t("activity.pickSession")} />
      <ReadState loading={candidates.loading} hasData={candidates.hasData} error={candidates.error} onRetry={() => void candidates.refresh()} />
      <ReadState loading={source.loading} hasData={source.hasData} error={source.error} onRetry={() => void source.refresh()} />
      <ReadState loading={resource.loading} hasData={resource.hasData} error={resource.error} onRetry={() => void resource.refresh()} />
      {resource.hasData && <span className="dim" role="status">{t("common.total", { n: events.length })}</span>}

      <Card size="small" className="hud activity-live" title={t("activity.liveTitle")}>
        <SessionScope session={selected} />
        <SessionConnectionState sessionId={selected?.id} />
        {timeline.length === 0 ? (
          <span className="dim">{t("activity.liveEmpty")}</span>
        ) : (
          timeline
            .slice(-12)
            .reverse()
            .map((tl, i) => (
              <div key={i} className={`timeline-item tl-${tl.kind}`}>
                <TimelineTag kind={tl.kind} ns="activity" />
                <span className="tl-text">{tl.text}</span>
              </div>
            ))
        )}
      </Card>

        <div className="event-stream">
          {events.length === 0 && !resource.loading && !resource.error && <BrandEmpty description={!sid ? t("activity.pickSession") : filters.active ? t("ux.noResults") : t("activity.empty")} />}
          {events
            .slice()
            .reverse()
            .map((e, i) => {
              const d = describe(e, t);
              return (
                <details key={`${sid}:${e.id ?? `${JSON.stringify(e)}:${i}`}`} className={`event-entry ${eventGroup(d.tag)}`}><summary className={`event-row ${eventGroup(d.tag)}`}>
                  <Tag color={d.color} className="mono">
                    {d.tag}
                  </Tag>
                  <span className="event-text">{d.text}</span>
                  <time className="mono dim event-time" dateTime={e.createdAt} title={fullTime(e.createdAt)}>{relativeTime(e.createdAt)}</time>
                </summary><pre className="page-full-text" tabIndex={0}>{JSON.stringify(e, null, 2)}</pre></details>
              );
            })}
        </div>
    </div>
  );
}

/** 明确只过滤本次已加载记录，不冒充服务端完整历史检索。 */
function useEventFilters() {
  const [kind, setKind] = useState("");
  const [from, setFrom] = useState("");
  const [to, setTo] = useState("");
  return { kind, setKind, from, setFrom, to, setTo, active: Boolean(kind.trim() || from || to),
    matches: (type: string, at: string) => type.toLocaleLowerCase().includes(kind.trim().toLocaleLowerCase())
      && (!from || Date.parse(at) >= Date.parse(from)) && (!to || Date.parse(at) <= Date.parse(to)),
  };
}
function EventFilters({ filters }: { filters: ReturnType<typeof useEventFilters> }) {
  const t = useT();
  return <>
    <Input allowClear aria-label={t("activity.kindFilter")} placeholder={t("activity.kindFilter")} value={filters.kind} onChange={(event) => filters.setKind(event.target.value)} />
    <label className="event-date-filter">{t("activity.from")}<Input type="datetime-local" value={filters.from} onChange={(event) => filters.setFrom(event.target.value)} /></label>
    <label className="event-date-filter">{t("activity.to")}<Input type="datetime-local" value={filters.to} onChange={(event) => filters.setTo(event.target.value)} /></label>
    <Button disabled={!filters.active} onClick={() => { filters.setKind(""); filters.setFrom(""); filters.setTo(""); }}>{t("activity.clearFilters")}</Button>
    <span className="dim">{t("activity.loadedOnly")}</span>
  </>;
}
