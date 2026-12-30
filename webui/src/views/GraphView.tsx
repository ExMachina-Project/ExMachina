/** 会话固定的编排视图；默认对象只筛选候选，点击才打开另一执行。 */
import React from "react";
import { Button, Select, message } from "antd";
import { BrandEmpty } from "../components/BrandEmpty";
import { useExm } from "../store";
import { PageHeader } from "../components/PageHeader";
import { TaskGraphDag } from "../components/TaskGraphDag";
import { ReadState, SessionScope } from "../components/PageState";
import { SessionStopButton } from "../components/SessionStopButton";
import { OperationFilter, useOperationFilter } from "../components/OperationFilter";
import { useReadResource } from "../hooks/useReadResource";
import { api } from "../api";
import { useT } from "../i18n/core";

export function GraphView(): React.ReactElement {
  const t = useT();
  const { graph, selectedSession, sessionId, selectSession, running, sessionLoading, sessionError } = useExm();
  const filter = useOperationFilter();
  const candidates = useReadResource(`graph:${filter.queryKey}`,
    () => api.listAllSessions(filter.binding), filter.enabled);
  const sessions = candidates.data ?? [];
  const choices = selectedSession && !sessions.some((item) => item.id === selectedSession.id) ? [selectedSession, ...sessions] : sessions;
  const open = (id: string) => { void selectSession(id).catch((error) => message.error(String(error))); };
  return <div className="pane-wrap graph-pane">
    <PageHeader en="DAG" title={t("graph.title", { session: selectedSession?.title ?? t("graph.noSession") })}
      desc={t(graph?.nodes?.length ? "graph.desc" : "graph.descEmpty")} scope={<SessionScope />}
      actions={<>
        <OperationFilter filter={filter} />
        <Select className="resource-picker" size="small" showSearch optionFilterProp="label" loading={candidates.loading}
          value={sessionId ?? undefined} onChange={open} aria-label={t("graph.pickSession")}
          options={choices.map((item) => ({ value: item.id, label: item.title }))} placeholder={t("graph.pickSession")} />
        <Button size="small" onClick={() => { void candidates.refresh(); if (sessionId) open(sessionId); }}>{t("common.refresh")}</Button>
        <SessionStopButton sessionId={sessionId} running={running} />
      </>} />
    <ReadState loading={candidates.loading} hasData={candidates.hasData} error={candidates.error} onRetry={() => void candidates.refresh()} />
    <ReadState loading={sessionLoading} hasData={Boolean(selectedSession)} error={sessionError} onRetry={sessionId ? () => open(sessionId) : undefined} />
    {graph?.nodes?.length ? <TaskGraphDag key={sessionId} graph={graph} /> : !sessionLoading && !sessionError && <BrandEmpty description={t("graph.empty")} className="graph-empty" />}
  </div>;
}
