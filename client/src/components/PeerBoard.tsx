import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, Button, Card, Checkbox, Collapse, Input, Modal, Select, Tag } from "antd";
import type { PeerApi, PeerControl, PeerRun, PeerRunSummary, PeerWriteResolution } from "../api/peer";
import type { Translate } from "../translate";
import type { ApprovalItem } from "../types";

type BoardOwner = { sessionId: string; groupId: string; workspace: string; api: PeerApi };
type BoardDecision = { run: PeerRun; owner: BoardOwner; selection: object; eventVersion: number };

/** 按原会话/冻结项目读取；事件仅失效快照，所有裁决带用户看到的版本。 */
export function PeerBoard({ api, sessionId, groupId, workspace, approvals, refreshVersion, connected, onEvidence, t, readOnly = false }: BoardOwner & {
  approvals: readonly Pick<ApprovalItem, "sessionId" | "approvalId" | "agentId">[]; refreshVersion: number; connected: boolean;
  onEvidence: (session: string) => void; t: Translate; readOnly?: boolean;
}) {
  const [runs, setRuns] = useState<PeerRunSummary[]>([]);
  const [selected, setSelected] = useState<string>();
  const [run, setRun] = useState<PeerRun | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [needsRead, setNeedsRead] = useState(false);
  const changedMessage = t("peer.snapshotChanged");
  const [dispute, setDispute] = useState<BoardDecision & { task: string; revision: number; reason: string } | null>(null);
  const [verification, setVerification] = useState<BoardDecision & { resolution?: PeerWriteResolution; evidence: string; quiescent: boolean } | null>(null);
  const generation = useRef(0); const alive = useRef(true); const busyRef = useRef(false);
  const ownerRef = useRef<BoardOwner>({ sessionId, groupId, workspace, api });
  if (ownerRef.current.sessionId !== sessionId || ownerRef.current.groupId !== groupId || ownerRef.current.workspace !== workspace || ownerRef.current.api !== api) {
    ownerRef.current = { sessionId, groupId, workspace, api };
  }
  const owner = ownerRef.current;
  const selectionRef = useRef({ id: selected });
  if (selectionRef.current.id !== selected) selectionRef.current = { id: selected };
  const reading = useRef<AbortController | null>(null); const writing = useRef<AbortController | null>(null);
  const confirmations = useRef(new Set<{ destroy: () => void }>());
  const interaction = useRef({ selected, run, needsRead, connected, readOnly, refreshVersion });
  interaction.current = { selected, run, needsRead, connected, readOnly, refreshVersion };
  const dismiss = () => { confirmations.current.forEach((confirmation) => confirmation.destroy()); confirmations.current.clear(); };
  useLayoutEffect(() => { alive.current = true; return () => {
    alive.current = false; generation.current += 1; reading.current?.abort(); writing.current?.abort(); dismiss();
  }; }, []);
  useLayoutEffect(() => {
    generation.current += 1; reading.current?.abort(); writing.current?.abort(); dismiss();
    setRuns([]); setSelected(undefined); setRun(null); setError(""); setNeedsRead(false); setLoading(false); setDispute(null); setVerification(null);
  }, [owner]);
  useLayoutEffect(() => {
    const hadOriginal = interaction.current.run !== null || writing.current !== null;
    if (!connected || readOnly) { writing.current?.abort(); dismiss(); setDispute(null); setVerification(null); }
    if (!connected) { generation.current += 1; reading.current?.abort(); if (hadOriginal) setNeedsRead(true); setLoading(false); }
  }, [connected, readOnly]);
  useLayoutEffect(() => {
    if (writing.current) { writing.current.abort(); setNeedsRead(true); }
  }, [refreshVersion]);
  const load = useCallback(async (manual = false) => {
    if (busyRef.current || !connected || !workspace || ownerRef.current !== owner) return;
    const request = ++generation.current; setLoading(true);
    const wanted = selectionRef.current.id;
    const abort = new AbortController(); reading.current?.abort(); reading.current = abort;
    const current = () => alive.current && ownerRef.current === owner && generation.current === request && !abort.signal.aborted;
    try {
      const list = await api.list(sessionId, workspace, abort.signal);
      if (!current()) return;
      if (list.some((item) => item.groupId !== groupId)) throw new Error(changedMessage);
      const summary = wanted ? list.find((item) => item.id === wanted) : list.at(-1);
      if (wanted && !summary) throw new Error(changedMessage);
      const id = summary?.id;
      const detail = id ? await api.detail(sessionId, id, workspace, abort.signal) : null;
      if (!current()) return;
      if (detail && (detail.groupId !== groupId || detail.revision < summary!.revision
        || (interaction.current.run?.id === detail.id && interaction.current.run.revision > detail.revision))) throw new Error(changedMessage);
      setRuns(list); setSelected(id); setRun(detail);
      if (manual) setNeedsRead(false);
      setError("");
    } catch (cause) { if (current()) { setError(String(cause)); setNeedsRead(true); } }
    finally { if (current()) setLoading(false); if (reading.current === abort) reading.current = null; }
  }, [api, sessionId, groupId, workspace, connected, owner, changedMessage]);
  useEffect(() => { if (!interaction.current.needsRead && !busy) void load(); return () => { generation.current += 1; reading.current?.abort(); }; }, [load, refreshVersion, busy]);
  const decision = (snapshot: PeerRun): BoardDecision => ({ run: snapshot, owner, selection: selectionRef.current, eventVersion: refreshVersion });
  const commit = async (frozen: BoardDecision, command?: PeerControl): Promise<boolean> => {
    const snapshot = frozen.run; const current = interaction.current;
    if (!alive.current || busyRef.current || current.readOnly || current.needsRead || !current.connected) return false;
    if (ownerRef.current !== frozen.owner || selectionRef.current !== frozen.selection || current.refreshVersion !== frozen.eventVersion
      || current.selected !== snapshot.id || current.run !== snapshot || snapshot.sessionId !== sessionId || snapshot.groupId !== groupId) { setError(t("peer.snapshotChanged")); return false; }
    busyRef.current = true; setBusy(true); generation.current += 1;
    reading.current?.abort(); const abort = new AbortController(); writing.current = abort;
    try {
      const result = command ? await api.control(sessionId, snapshot.id, workspace, snapshot.revision, command, abort.signal)
        : await api.recover(sessionId, snapshot.id, workspace, snapshot.revision, abort.signal);
      if (!alive.current || ownerRef.current !== frozen.owner) return false;
      if (abort.signal.aborted || !interaction.current.connected || interaction.current.readOnly
        || interaction.current.refreshVersion !== frozen.eventVersion || selectionRef.current !== frozen.selection) { setNeedsRead(true); return false; }
      if (result.groupId !== groupId || result.instances.length !== snapshot.instances.length || snapshot.instances.some((original) =>
        !result.instances.some((member) => member.id === original.id && member.definitionId === original.definitionId && member.evidenceSession === original.evidenceSession))) {
        throw new Error(changedMessage);
      }
      setRun(result); setRuns((list) => list.map((item) => item.id === result.id ? result : item)); setError("");
      return true;
    } catch (cause) {
      if (alive.current && ownerRef.current === frozen.owner) { setError(`${String(cause)} · ${t("peer.noReplay")}`); setNeedsRead(true); }
      return false;
    } finally { if (writing.current === abort) writing.current = null; busyRef.current = false; if (alive.current) { setBusy(false); setLoading(false); } }
  };
  const confirm = (snapshot: PeerRun, command?: PeerControl) => {
    if (interaction.current.readOnly) return;
    const member = command && "instanceId" in command ? snapshot.instances.find((item) => item.id === command.instanceId) : undefined;
    const frozen = decision(snapshot); const confirmation = Modal.confirm({ title: t("peer.confirm"),
    content: <div style={{ overflowWrap: "anywhere" }}>
      <p>{groupId} · {sessionId} · {workspace}</p>
      <p>{snapshot.id} · revision {snapshot.revision} · {command?.action ?? "recover"}</p>
      {member && <p><b>{t(command?.action === "stop_instance" ? "peer.stopInstance" : "peer.changeReporter")}</b><br />
        {member.name} · {member.id} · {member.evidenceSession}</p>}
      {command?.action === "accept_task" && <p>{command.taskId} · revision {command.expectedTaskRevision}</p>}
      <p>{t("peer.noReplay")}</p>
    </div>,
    onOk: () => commit(frozen, command), afterClose: () => confirmations.current.delete(confirmation) });
    confirmations.current.add(confirmation); return confirmation;
  };
  const disabled = readOnly || busy || loading || needsRead || !connected || !workspace;
  const memberName = (id: string | null) => {
    const member = run?.instances.find((item) => item.id === id);
    return member ? `${member.name} · ${member.id}` : id ?? "—";
  };
  return <section data-testid="peer-board" style={{ minWidth: 0, padding: 8, overflowWrap: "anywhere" }}>
    <Collapse items={[{ key: "board", label: t("peer.board"), children: <>
      <p>{t("peer.boardHint")}</p>
      {!workspace && <Alert type="error" title={t("peer.workspaceRequired")} />}
      {!connected && <Alert type="warning" title={t("peer.disconnected")} />}
      <div style={{ display: "flex", flexWrap: "wrap", gap: 8, marginBottom: 8 }}>
        <Select aria-label={t("peer.run")} value={selected} style={{ flex: "1 1 200px", minWidth: 0 }} disabled={busy || loading}
          options={runs.map((item) => ({ value: item.id, label: `${item.status} · ${item.objective.slice(0, 45)} · ${item.id}` }))}
          onChange={(id) => { generation.current += 1; reading.current?.abort(); selectionRef.current = { id }; setRun(null); setSelected(id); setNeedsRead(false); setDispute(null); setVerification(null); void load(true); }} />
        <Button aria-label={t("peer.refresh")} loading={loading} disabled={busy || !workspace || !connected} onClick={() => void load(true)}>{t("peer.refresh")}</Button>
      </div>
      {error && <Alert type="error" title={error} />}
      {needsRead && <Alert type="warning" title={t("peer.noReplay")} />}
      {!run && !loading && !error && <p>{t("peer.empty")}</p>}
      {run && <>
        <p><Tag>{t(`peer.run.${run.status}`)}</Tag>{run.id} · revision {run.revision}</p>
        <p>{t("peer.budget", { calls: run.modelCalls, tokens: run.knownTokens, reserved: run.reservedTokens })}</p>
        <p data-peer-reporter={run.reporter}>{t("peer.reporter")}: {memberName(run.reporter)} · {run.reporterReason}</p>
        {!readOnly && <div style={{ display: "flex", flexWrap: "wrap", gap: 8, marginBottom: 8 }}>
          <Select aria-label={t("peer.changeReporter")} value={run.reporter} style={{ flex: "1 1 200px", minWidth: 0 }} disabled={disabled || run.status !== "active"}
            options={run.instances.map((member) => ({ value: member.id, label: `${member.name} · ${member.id}`, disabled: ["stopped", "interrupted"].includes(member.status) }))}
            onChange={(id) => confirm(run, { action: "set_reporter", instanceId: id })} />
          <Button danger disabled={disabled || run.status !== "active"} onClick={() => confirm(run, { action: "stop_run" })}>{t("peer.stopRun")}</Button>
          <Button disabled={disabled || run.status !== "active"} onClick={() => confirm(run)}>{t("peer.recover")}</Button>
        </div>}
        {run.blockers.map((blocker, index) => <Alert key={index} type="warning" title={blocker} />)}
        {run.projectWrite && <Card size="small" title={t("peer.projectWrite")} style={{ marginBottom: 8 }} data-testid="peer-project-write">
          <p>{t("peer.writeHint")}</p>
          <p>epoch {run.projectWrite.epoch} · {run.projectWrite.actionDigest}</p>
          {run.projectWrite.pendingInstance && <>
            <Alert type="warning" title={t("peer.writePending", { instance: memberName(run.projectWrite.pendingInstance) })} />
            {run.projectWrite.actions.map((action) => <p key={action.id}>{action.tool} · {action.callId} · {action.state}<br />{action.id}</p>)}
            {!readOnly && <Button disabled={disabled || run.status === "active" || run.projectWrite.hasLiveHost || run.projectWrite.storageUnconfirmed}
              onClick={() => setVerification({ ...decision(run), evidence: "", quiescent: false })}>{t("peer.verifyWrite")}</Button>}
          </>}
          {run.projectWrite.storageUnconfirmed && <Alert type="error" title={t("peer.writeStorageUnknown")} />}
          {run.projectWrite.lastVerification && <p>{t("peer.writeVerified")}: {t(`peer.write.${run.projectWrite.lastVerification.resolution}`)}<br />
            {run.projectWrite.lastVerification.evidence}<br />{run.projectWrite.lastVerification.actor} · {run.projectWrite.lastVerification.occurredAt}</p>}
        </Card>}
        <h4>{t("peer.instances")}</h4>
        {run.instances.map((member) => <Card key={member.id} data-peer-instance={member.id} size="small" style={{ marginBottom: 8 }}>
          <b>{member.name}</b> <Tag>{t(`peer.instance.${member.status}`)}</Tag>
          <p>{member.id}<br />{member.definitionId} · {member.modelCalls}<br />{member.evidenceSession}</p>
          {approvals.filter((item) => item.sessionId === member.evidenceSession && item.agentId === member.definitionId).map((item) =>
            <p key={item.approvalId} data-peer-approval={item.approvalId}><Tag color="warning">{t("peer.pendingApproval")}</Tag>{item.approvalId}</p>)}
          <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
            <Button onClick={() => onEvidence(member.evidenceSession)}>{t("peer.evidence")}</Button>
            {!readOnly && <Button danger disabled={disabled || run.status !== "active" || ["stopped", "interrupted"].includes(member.status)}
              onClick={() => confirm(run, { action: "stop_instance", instanceId: member.id })}>{t("peer.stopInstance")}</Button>}
          </div>
        </Card>)}
        <h4>{t("peer.tasks")}</h4>
        {run.tasks.map((task) => <Card key={task.id} size="small" style={{ marginBottom: 8 }} data-peer-task={task.id}>
          <Tag>{t(`peer.task.${task.status}`)}</Tag><b>{task.objective}</b>
          <p>{task.id} · revision {task.revision}<br />{t("peer.owner")}: {memberName(task.owner)}{task.transfer ? ` → ${memberName(task.transfer.to)}` : ""}</p>
          <ul>{task.acceptance.map((item, index) => <li key={index}>{item}</li>)}</ul>
          <p>{t("peer.dependencies")}: {task.dependencies.join(", ") || "—"}</p>
          <p>{t("peer.evidenceRefs")}: {task.evidence.join(", ") || "—"}</p>
          {task.result && <p style={{ whiteSpace: "pre-wrap" }}>{task.result}</p>}
          {task.blockers.map((blocker, index) => <Alert key={index} type="warning" title={blocker} />)}
          {!readOnly && <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
            <Button disabled={disabled || task.status !== "review" || task.completionReason !== "completed" || !!task.blockers.length}
              onClick={() => confirm(run, { action: "accept_task", taskId: task.id, expectedTaskRevision: task.revision })}>{t("peer.accept")}</Button>
            <Button disabled={disabled || task.blockers.length >= 16} onClick={() => setDispute({ ...decision(run), task: task.id, revision: task.revision, reason: "" })}>{t("peer.dispute")}</Button>
          </div>}
        </Card>)}
        <Collapse items={[{ key: "messages", label: t("peer.messages", { count: run.messages.length }), children: run.messages.map((item) => <p key={item.id} data-peer-message={item.id}>
          <b>{memberName(item.fromInstance)} → {memberName(item.toInstance)}</b><br />{item.id} · {item.taskRef}<br />{item.text}
        </p>) }]} />
        {run.report && <pre style={{ whiteSpace: "pre-wrap", fontFamily: "inherit" }}>{run.report}</pre>}
      </>}
    </> }]} />
    {!readOnly && dispute && <Modal open title={t("peer.dispute")} onCancel={() => setDispute(null)} okButtonProps={{ disabled: disabled || !dispute.reason.trim() }}
      onOk={async () => { if (await commit(dispute, { action: "dispute_task", taskId: dispute.task, expectedTaskRevision: dispute.revision, reason: dispute.reason }) && alive.current) setDispute(null); }}>
      <p>{dispute.run.id} · revision {dispute.run.revision}</p>
      <Input.TextArea aria-label={t("peer.disputeReason")} maxLength={512} value={dispute.reason} onChange={(event) => setDispute({ ...dispute, reason: event.target.value })} />
    </Modal>}
    {!readOnly && verification && <Modal open title={t("peer.verifyWrite")} onCancel={() => { if (!busy) setVerification(null); }} confirmLoading={busy}
      okButtonProps={{ disabled: disabled || !verification.quiescent || !verification.resolution || !verification.evidence.trim() }}
      onOk={async () => {
        const project = verification.run.projectWrite;
        if (!project || !verification.resolution || !verification.quiescent) return;
        if (await commit(verification, { action: "verify_project_write", expectedEpoch: project.epoch, actionDigest: project.actionDigest,
          writerQuiescent: verification.quiescent, resolution: verification.resolution, evidence: verification.evidence }) && alive.current) setVerification(null);
      }}>
      <p>{verification.run.id} · revision {verification.run.revision} · epoch {verification.run.projectWrite?.epoch}</p>
      <Alert type="warning" title={t("peer.writeHint")} />
      <Select aria-label={t("peer.writeResolution")} placeholder={t("peer.writeResolution")} style={{ width: "100%", marginBlock: 12 }} value={verification.resolution}
        options={(["confirmed_applied", "confirmed_not_applied"] as const).map((value) => ({ value, label: t(`peer.write.${value}`) }))}
        onChange={(resolution) => setVerification({ ...verification, resolution })} />
      <Input.TextArea aria-label={t("peer.writeEvidence")} placeholder={t("peer.writeEvidence")} maxLength={1024} value={verification.evidence}
        onChange={(event) => setVerification({ ...verification, evidence: event.target.value })} />
      <Checkbox checked={verification.quiescent} style={{ marginBlock: 12 }} onChange={(event) => setVerification({ ...verification, quiescent: event.target.checked })}>{t("peer.writerQuiescent")}</Checkbox>
    </Modal>}
  </section>;
}
