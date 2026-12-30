/** Pending approvals stay in their source conversation; batches grant one-time permission only. */
import { useEffect, useMemo, useRef, useState } from "react";
import type React from "react";
import { Button, Checkbox, Drawer, Modal, Tag, message } from "antd";
import { BellOutlined, CheckOutlined, CloseOutlined } from "@ant-design/icons";
import type { ApprovalItem } from "../types";
import { useExm } from "../store";
import { operationContext } from "../operationState";
import { useT } from "../i18n/core";
import { BrandEmpty } from "./BrandEmpty";

export function SessionApprovalsDrawer({ sessionId, sessionTitle, onClose }: {
  sessionId: string;
  sessionTitle: string;
  onClose: () => void;
}): React.ReactElement {
  const t = useT();
  const approvals = useExm((state) => state.approvals);
  const items = useMemo(() => approvals.filter((item) => item.sessionId === sessionId), [approvals, sessionId]);
  const [selected, setSelected] = useState<string[]>([]);
  const [decision, setDecision] = useState<{ approve: boolean; items: ApprovalItem[] } | null>(null);
  const [busy, setBusy] = useState(false);
  const active = useRef(true);
  const processing = useRef(false);
  const revision = useRef(operationContext.getState().revision);
  useEffect(() => {
    active.current = true;
    const unsubscribe = useExm.subscribe((state, previous) => {
      if (state.sessionId !== previous.sessionId) active.current = false;
    });
    return () => { active.current = false; unsubscribe(); };
  }, []);
  useEffect(() => {
    setSelected((previous) => previous.filter((id) => items.some((item) => item.approvalId === id)));
  }, [items]);
  const selectedItems = items.filter((item) => selected.includes(item.approvalId));
  const isCurrent = () => active.current && useExm.getState().sessionId === sessionId
    && operationContext.getState().revision === revision.current;

  const decide = async () => {
    if (!decision || processing.current || !isCurrent()) return;
    processing.current = true;
    setBusy(true);
    let done = 0;
    let failed = 0;
    let skipped = 0;
    try {
      for (const item of decision.items) {
        // A navigation cancels unsent decisions, not commands already explicitly approved.
        if (!isCurrent()) return;
        const pending = useExm.getState().approvals.find((entry) => entry.approvalId === item.approvalId);
        if (!pending || pending.sessionId !== sessionId || pending.command !== item.command || pending.agentId !== item.agentId) {
          skipped += 1;
          continue;
        }
        const result = await useExm.getState().decideApproval(item.approvalId, decision.approve, "once");
        if (!result || result.status === "failed") failed += 1;
        else done += 1;
      }
      if (isCurrent()) {
        const summary = t("approvals.batchResult", { done, failed, skipped });
        if (failed || skipped) message.warning(summary);
        else message.success(summary);
      }
    } finally {
      processing.current = false;
      if (active.current) {
        setBusy(false);
        setDecision(null);
      }
    }
  };

  return <>
    <Drawer
      open
      title={<span><BellOutlined /> {t("chat.approvalsOpen")}</span>}
      className="session-approvals-drawer"
      width="min(640px, 100vw)"
      onClose={onClose}
      closable={!busy}
      maskClosable={!busy}
      keyboard={!busy}
      footer={<div className="approval-batch-footer">
        <span className="dim">{t("approvals.selected", { n: selectedItems.length })}</span>
        <Button type="primary" icon={<CheckOutlined />} aria-label={t("approvals.batchApprove")} disabled={!selectedItems.length || busy}
          onClick={() => setDecision({ approve: true, items: selectedItems })}>{t("approvals.batchApprove")}</Button>
        <Button danger icon={<CloseOutlined />} aria-label={t("approvals.batchReject")} disabled={!selectedItems.length || busy}
          onClick={() => setDecision({ approve: false, items: selectedItems })}>{t("approvals.batchReject")}</Button>
      </div>}
    >
      <div className="approval-batch-session"><strong>{sessionTitle || sessionId}</strong><small className="mono dim">{sessionId}</small></div>
      <p className="dim">{t("approvals.sessionHint")}</p>
      {items.length ? <>
        <Checkbox disabled={busy} checked={selectedItems.length === items.length}
          indeterminate={selectedItems.length > 0 && selectedItems.length < items.length}
          onChange={(event) => setSelected(event.target.checked ? items.map((item) => item.approvalId) : [])}>
          {t("approvals.selectAll")}
        </Checkbox>
        <ul className="approval-batch-list">
          {items.map((item) => <li key={item.approvalId} className="approval-batch-item" data-approval-id={item.approvalId}>
            <Checkbox disabled={busy} checked={selected.includes(item.approvalId)}
              aria-label={t("approvals.selectCommand", { command: item.command })}
              onChange={(event) => setSelected((previous) => event.target.checked
                ? [...previous.filter((id) => id !== item.approvalId), item.approvalId]
                : previous.filter((id) => id !== item.approvalId))} />
            <div className="approval-batch-command">
              <span className="mono dim">{item.agentId}</span>
              {item.command.startsWith("[root] ") && <Tag color="error">{t("approval.rootElevation")}</Tag>}
              {item.command.startsWith("[meta] ") && <Tag color="purple">{t("approval.metaProposal")}</Tag>}
              <pre className="approval-cmd">{item.command}</pre>
            </div>
          </li>)}
        </ul>
      </> : <BrandEmpty description={t("approvals.emptySession")} />}
    </Drawer>
    <Modal
      open={decision !== null}
      className="approval-batch-confirm"
      title={t(decision?.approve ? "approvals.confirmApprove" : "approvals.confirmReject", { n: decision?.items.length ?? 0 })}
      okText={t(decision?.approve ? "chat.approvalApprove" : "approvals.reject")}
      okButtonProps={{ danger: !decision?.approve, "aria-label": t(decision?.approve ? "chat.approvalApprove" : "approvals.reject") }}
      cancelButtonProps={{ disabled: busy, "aria-label": t("common.cancel") }}
      confirmLoading={busy}
      closable={!busy}
      maskClosable={!busy}
      keyboard={!busy}
      onCancel={() => { if (!busy) setDecision(null); }}
      onOk={() => void decide()}
    >
      <p>{t(decision?.approve ? "approvals.confirmOnce" : "approvals.confirmDeny", { session: sessionTitle || sessionId })}</p>
      <div className="approval-batch-preview">{decision?.items.map((item) =>
        <pre className="approval-cmd" key={item.approvalId}>{item.command}</pre>)}
      </div>
    </Modal>
  </>;
}
