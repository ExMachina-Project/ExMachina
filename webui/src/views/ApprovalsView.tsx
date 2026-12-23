/** 全实例待决默认可见；筛选只读，裁决始终锚定原审批单。 */
import { useEffect, useRef, useState } from "react";
import { Button, Empty, Input, Modal, Pagination, Select, Tag, message } from "antd";
import { ReloadOutlined } from "@ant-design/icons";
import { api, isDestructiveCommand, type ApprovalRequest } from "../api";
import { PageHeader } from "../components/PageHeader";
import { OperationFilter, useOperationFilter } from "../components/OperationFilter";
import { PageToolbar, ReadState, ScopeBadge } from "../components/PageState";
import { useReadResource } from "../hooks/useReadResource";
import { openOperationSession } from "../operationContext";
import { canLeaveSettings } from "../settingsNavigation";
import { useExm } from "../store";
import { fullTime } from "../time";
import { useT } from "../i18n/core";

const onceOnlyApproval = (command: string) => command.startsWith("[") || isDestructiveCommand(command);
const PAGE_SIZE = 25;
const APPROVAL_SOURCE_FIELDS = ["id", "sessionId", "agentId", "command", "nodeId", "originUser", "originRole", "createdAt"] as const;
const sameSource = (left: ApprovalRequest, right: ApprovalRequest) => APPROVAL_SOURCE_FIELDS.every((key) => left[key] === right[key]);

export function ApprovalsView() {
  const t = useT();
  const filter = useOperationFilter("all");
  const [status, setStatus] = useState<string | undefined>("pending");
  const [search, setSearch] = useState("");
  const [decision, setDecision] = useState<{ item: ApprovalRequest; approve: boolean } | null>(null);
  const [scope, setScope] = useState<"once" | "session" | "allowlist">("once");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const pending = useRef(false);
  const active = useRef(true);
  useEffect(() => { active.current = true; return () => { active.current = false; }; }, []);
  const allPending = useReadResource("approvals:global-pending", () => api.listApprovals("pending", 1000));
  const resource = useReadResource(`approvals:${status}:${filter.queryKey}`,
    () => api.listApprovals(status, 1000, filter.binding), filter.enabled);
  const refresh = async () => { await Promise.all([resource.refresh(), allPending.refresh(), useExm.getState().refreshPendingApprovals()]); };
  useEffect(() => {
    const timer = window.setInterval(() => { void resource.refresh(); void allPending.refresh(); }, 15000);
    return () => window.clearInterval(timer);
  }, [resource.refresh, allPending.refresh]);
  const items = (resource.data ?? []).filter((item) => `${item.id} ${item.sessionId} ${item.agentId} ${item.command} ${item.originUser ?? ""}`.toLocaleLowerCase().includes(search.trim().toLocaleLowerCase()));
  const pageKey = JSON.stringify([status, filter.queryKey, search]);
  const [pagination, setPagination] = useState({ key: pageKey, page: 1 });
  const page = Math.min(pagination.key === pageKey ? pagination.page : 1, Math.max(1, Math.ceil(items.length / PAGE_SIZE)));
  const visible = items.slice((page - 1) * PAGE_SIZE, page * PAGE_SIZE);
  const decide = async () => {
    if (!decision || pending.current || !active.current) return;
    const snapshot = decision;
    const decisionScope = onceOnlyApproval(snapshot.item.command) ? "once" : scope;
    pending.current = true; setSaving(true); setError(null);
    try {
      // 弹窗期间侧栏和列表可更新；只允许裁决捕获且仍待决的原单。
      const current = (await api.listApprovals("pending", 1000)).find((item) => item.id === snapshot.item.id);
      // 已离开页面时不发送仍未发出的裁决；改侧栏默认不影响此原单。
      if (!active.current) return;
      if (!current || !sameSource(current, snapshot.item)) throw new Error(t("approvals.changed"));
      const result = await api.decideApproval(current.id, snapshot.approve, decisionScope);
      if (!sameSource(result, current)) throw new Error(t("operation.scopeMismatch"));
      if (snapshot.approve ? !["failed", "approved", "executed"].includes(result.status) : result.status !== "denied") throw new Error(t("approvals.changed"));
      if (!active.current) return;
      setDecision(null);
      if (result.status === "failed") message.warning(t("approvals.approvedFailed", { id: current.id }));
      else if (result.status === "approved") message.success(t("approvals.approvedNotExecuted", { id: current.id }));
      else if (result.status === "executed") message.success(t("approvals.approvedExecuted", { id: current.id }));
      else if (result.status === "denied") message.success(t("approvals.rejected", { id: current.id }));
      await refresh();
    } catch (failure) { if (active.current) setError(String(failure)); }
    finally { pending.current = false; if (active.current) setSaving(false); }
  };
  return <div className="pane-wrap scope-managed-page approvals-pane">
    <PageHeader en="APPROVALS" title={t("nav.approvals")} desc={t("approvals.desc")}
      scope={<ScopeBadge source="instance">{t("approvals.globalPending", { count: allPending.data ? `${allPending.data.length}${allPending.data.length === 1000 ? "+" : ""}` : "—" })}</ScopeBadge>}
      actions={<Button aria-label={t("common.refresh")} icon={<ReloadOutlined />} onClick={() => void refresh()}>{t("common.refresh")}</Button>} />
    <ReadState loading={allPending.loading} hasData={allPending.hasData} error={allPending.error} onRetry={() => void allPending.refresh()} />
    <PageToolbar><OperationFilter filter={filter} />
      <Select aria-label={t("approvals.colStatus")} value={status ?? "all"} onChange={(value) => setStatus(value === "all" ? undefined : value)} options={[
        { value: "pending", label: t("approvals.tabPending") }, { value: "all", label: t("approvals.tabAll") },
        { value: "approved", label: t("approvals.stApproved") }, { value: "executed", label: t("approvals.stExecuted") },
        { value: "denied", label: t("approvals.stRejected") }, { value: "failed", label: t("approvals.stFailed") },
      ]} />
      <Input allowClear aria-label={t("common.search")} placeholder={t("common.search")} value={search} onChange={(event) => setSearch(event.target.value)} />
      {resource.hasData && <span className="dim" role="status">{t("common.total", { n: items.length })}{resource.data?.length === 1000 ? "+" : ""}</span>}
    </PageToolbar>
    <ScopeBadge source={filter.source} value={filter.selection === "all" ? t("scope.all") : filter.binding ?? t("operation.none")} />
    <ReadState loading={resource.loading} hasData={resource.hasData} error={resource.error} onRetry={() => void resource.refresh()} />
    {filter.enabled && !resource.loading && !resource.error && !items.length && <Empty description={t(search.trim() || filter.selection !== "all" ? "ux.noResults" : "approvals.empty")} />}
    <div className="approvals-list">{visible.map((item) => <article className="approval-entry" data-approval-id={item.id} key={item.id}>
      <div className="page-toolbar"><Tag color={item.status === "pending" ? "orange" : undefined}>{item.status}</Tag><span className="mono">{item.id}</span><time dateTime={item.createdAt}>{fullTime(item.createdAt)}</time></div>
      <ScopeBadge source="bound" value={`${item.sessionId || "—"} · ${item.agentId}`}>
        {item.sessionId && <Button size="small" onClick={() => {
          if (!canLeaveSettings()) return;
          void openOperationSession(item.sessionId).then((session) => { if (session) location.hash = "chat"; }).catch((failure) => message.error(String(failure)));
        }}>{t("approvals.openSource")}</Button>}
      </ScopeBadge>
      {item.originUser && <p>{item.originUser} · {item.originRole}</p>}
      <pre className="page-full-text" tabIndex={0}>{item.command}</pre>
      {item.result && <details><summary>{t("approvals.colResult")}</summary><pre className="page-full-text" tabIndex={0}>{item.result}</pre></details>}
      {item.status === "pending" && <div className="page-toolbar">{[true, false].map((approve) => <Button aria-label={t(approve ? "approvals.approve" : "approvals.reject")} key={String(approve)} danger={approve && onceOnlyApproval(item.command)} disabled={saving}
        onClick={() => { setScope("once"); setError(null); setDecision({ item: { ...item }, approve }); }}>{t(approve ? "approvals.approve" : "approvals.reject")}</Button>)}</div>}
    </article>)}</div>
    <Pagination className="approvals-pagination" size="small" simple current={page} pageSize={PAGE_SIZE} total={items.length} hideOnSinglePage showSizeChanger={false}
      onChange={(next) => setPagination({ key: pageKey, page: next })} />
    <Modal open={Boolean(decision)} title={t(decision?.approve ? "approvals.approve" : "approvals.reject")} confirmLoading={saving}
      onCancel={() => { if (!saving) setDecision(null); }} onOk={() => void decide()} okButtonProps={{ danger: Boolean(decision?.approve && onceOnlyApproval(decision.item.command)) }}>
      <ScopeBadge source="bound" value={decision ? `${decision.item.id} · ${decision.item.sessionId} · ${decision.item.agentId}` : null} />
      {decision?.item.originUser && <p>{decision.item.originUser} · {decision.item.originRole}</p>}
      <pre className="page-full-text" tabIndex={0}>{decision?.item.command}</pre>
      {decision?.approve && <Select disabled={saving || onceOnlyApproval(decision.item.command)} value={scope} aria-label={t("approvals.scope")} onChange={setScope} options={[
        { value: "once", label: t("approvals.once") }, { value: "session", label: t("approvals.session") }, { value: "allowlist", label: t("approvals.allowlist") },
      ]} />}
      <ReadState loading={false} hasData={false} error={error} />
    </Modal>
  </div>;
}
