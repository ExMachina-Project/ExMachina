/** 范围和读取反馈只解释状态，不改选择、不触发写操作。 */
import type { ReactNode } from "react";
import { Alert, Button, Empty, Spin } from "antd";
import { useT } from "../i18n/core";
import { useExm } from "../store";
import { useOperationContext } from "../operationContext";
import "../pageState.css";

export type ScopeSource = "instance" | "bound" | "override" | "default";

export function ScopeBadge({ source, value, children }: { source: ScopeSource; value?: string | null; children?: ReactNode }) {
  const t = useT();
  return <div className="page-scope" data-scope={source}>
    <span className="page-scope-label">{t(`scope.${source}`)}</span>
    {value && <span className="page-scope-value" title={value}>{value}</span>}
    {children && <span className="page-scope-hint">{children}</span>}
  </div>;
}

export function SessionScope({ session }: { session?: { id: string; title: string; groupId?: string } | null }) {
  const current = useExm((state) => state.selectedSession);
  const target = useOperationContext((state) => state.target);
  const t = useT();
  const resource = session === undefined ? current : session;
  const defaultBinding = target ? target.kind === "single" ? `single:${target.id}` : target.id : null;
  return <ScopeBadge source="bound" value={resource ? [resource.title, resource.groupId, resource.id].filter(Boolean).join(" · ") : t("scope.noSession")}>
    {resource?.groupId && defaultBinding && resource.groupId !== defaultBinding ? t("scope.keptResource") : t("scope.resourceHint")}
  </ScopeBadge>;
}

/** 断线只解释原资源的实时状态，不重选会话、不清理运行快照。 */
export function SessionConnectionState({ sessionId }: { sessionId?: string | null }) {
  const current = useExm((state) => state.sessionId);
  const connected = useExm((state) => state.wsConnected);
  const t = useT();
  return sessionId && sessionId === current && !connected
    ? <Alert className="page-read-state" data-read-state="disconnected" type="warning" showIcon title={t("status.reconnecting")} role="status" /> : null;
}

/** 已有数据时只加刷新/陈旧提示，绝不替换或清空列表。 */
export function ReadState({ loading, hasData, error, empty, filtered, onRetry }: {
  loading: boolean; hasData: boolean; error?: string | null; empty?: string; filtered?: boolean; onRetry?: () => void;
}) {
  const t = useT();
  if (error) return <Alert className="page-read-state" data-read-state={hasData ? "stale" : "failed"} type="error" showIcon
    title={t(hasData ? "read.stale" : "read.failed")} description={<div className="page-error-detail" tabIndex={0}>{error}</div>}
    action={onRetry ? <Button aria-label={t("common.refresh")} size="small" disabled={loading} onClick={onRetry}>{t("common.refresh")}</Button> : undefined} />;
  if (loading) return <div className="page-read-state page-loading" data-read-state={hasData ? "refreshing" : "loading"} role="status"><Spin size="small" />{t(hasData ? "read.refreshing" : "read.loading")}</div>;
  if (!hasData && empty) return <Empty className="page-read-state" description={filtered ? t("ux.noResults") : empty} />;
  return null;
}

export function PageToolbar({ children }: { children: ReactNode }) {
  return <div className="page-toolbar" role="group">{children}</div>;
}
