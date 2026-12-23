import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, Button, Card, Checkbox, Collapse, Drawer, Input, Modal, Pagination, Tag } from "antd";
import type { InstructionControl, InstructionInput, InstructionSnapshot, InstructionsApi } from "../api/instructions";
import type { Translate } from "../translate";

/** 各客户端共享原会话/CAS管理；刷新、重连及打开面板只读，不重放提交。 */
export function InstructionMemoryPanel({ api, sessionId, workspace, connected, refreshVersion, t }: {
  api: InstructionsApi; sessionId: string; workspace: string; connected: boolean; refreshVersion: number; t: Translate;
}) {
  const [open, setOpen] = useState(false); const [snapshot, setSnapshot] = useState<InstructionSnapshot | null>(null);
  const [loading, setLoading] = useState(false); const [busy, setBusy] = useState(false); const [error, setError] = useState(""); const [needsRead, setNeedsRead] = useState(false);
  const changedMessage = t("instructions.changed");
  const [drafts, setDrafts] = useState<Record<string, { text: string; revision: number }>>({});
  const [keep, setKeep] = useState<string[]>([]); const [page, setPage] = useState(1); const [query, setQuery] = useState("");
  const [keepInputs, setKeepInputs] = useState<string[]>([]);
  const [source, setSource] = useState<InstructionInput | null>(null); const [taskRef, setTaskRef] = useState("");
  const alive = useRef(true); const sequence = useRef(0); const writing = useRef(false); const controller = useRef<AbortController | null>(null);
  const reading = useRef<AbortController | null>(null);
  const confirmations = useRef(new Set<{ destroy: () => void }>());
  const identity = `${sessionId}\u0000${workspace}`; const owner = useRef({ identity, api, generation: 0 });
  if (owner.current.identity !== identity || owner.current.api !== api) owner.current = { identity, api, generation: owner.current.generation + 1 };
  const latest = useRef({ snapshot, connected, needsRead, refreshVersion }); latest.current = { snapshot, connected, needsRead, refreshVersion };
  const dismiss = () => { confirmations.current.forEach((confirmation) => confirmation.destroy()); confirmations.current.clear(); };
  useLayoutEffect(() => { alive.current = true; return () => { alive.current = false; sequence.current += 1; controller.current?.abort(); reading.current?.abort(); dismiss(); }; }, []);
  useLayoutEffect(() => {
    sequence.current += 1; controller.current?.abort(); reading.current?.abort(); dismiss(); setSnapshot(null); setSource(null); setDrafts({}); setKeep([]); setTaskRef("");
    setError(""); setNeedsRead(false); setPage(1); setLoading(false); setKeepInputs([]);
  }, [sessionId, workspace, api]);
  useLayoutEffect(() => {
    if (!connected) { sequence.current += 1; controller.current?.abort(); reading.current?.abort(); dismiss(); if (latest.current.snapshot || controller.current) setNeedsRead(true); setLoading(false); setSource(null); }
  }, [connected]);
  useLayoutEffect(() => {
    if (controller.current) { controller.current.abort(); setNeedsRead(true); }
    setSource(null);
  }, [refreshVersion]);
  const load = useCallback(async (manual = false) => {
    if (writing.current || !workspace || !connected) return;
    const request = ++sequence.current; const generation = owner.current.generation; setLoading(true); setSource(null); dismiss();
    const abort = new AbortController(); reading.current?.abort(); reading.current = abort;
    try {
      const result = await api.history(sessionId, workspace, abort.signal);
      if (!alive.current || sequence.current !== request || owner.current.generation !== generation || abort.signal.aborted) return;
      if (latest.current.snapshot && latest.current.snapshot.revision > result.revision) throw new Error(changedMessage);
      setSnapshot(result); setKeep([]); setKeepInputs([]); setError(""); if (manual) setNeedsRead(false);
    } catch (cause) { if (alive.current && sequence.current === request && owner.current.generation === generation && !abort.signal.aborted) { setError(String(cause)); setNeedsRead(true); } }
    finally { if (alive.current && sequence.current === request && owner.current.generation === generation) setLoading(false); if (reading.current === abort) reading.current = null; }
  }, [api, sessionId, workspace, connected, changedMessage]);
  useEffect(() => { if (open && connected && !latest.current.needsRead && !busy) void load(); return () => { sequence.current += 1; reading.current?.abort(); }; }, [open, connected, busy, refreshVersion, load]);
  const confirm = (frozen: InstructionSnapshot, command: InstructionControl) => {
    const generation = owner.current.generation; const request = sequence.current; const eventVersion = refreshVersion;
    const confirmation = Modal.confirm({ title: t("instructions.confirm"),
      content: <div style={{ overflowWrap: "anywhere" }}><p>{frozen.sessionId} · revision {frozen.revision}</p><p>{t("instructions.confirmHint")}</p>
        <pre style={{ whiteSpace: "pre-wrap", maxHeight: 240, overflow: "auto" }}>{JSON.stringify(command, null, 2)}</pre></div>,
      afterClose: () => confirmations.current.delete(confirmation),
      onOk: async () => {
        const current = latest.current;
        if (!alive.current || generation !== owner.current.generation || writing.current) return;
        if (!current.connected || current.needsRead || request !== sequence.current || eventVersion !== current.refreshVersion || current.snapshot !== frozen) {
          setError(changedMessage); setNeedsRead(true); return;
        }
        writing.current = true; setBusy(true); sequence.current += 1; reading.current?.abort(); setSource(null);
        const abort = new AbortController(); controller.current = abort;
        try {
          const result = await api.control(frozen.sessionId, workspace, frozen.revision, command, abort.signal);
          if (!alive.current || owner.current.generation !== generation) return;
          if (abort.signal.aborted || !latest.current.connected || eventVersion !== latest.current.refreshVersion) {
            setNeedsRead(true); return;
          }
          setSnapshot(result); setKeep([]); setKeepInputs([]); setError("");
          if (command.action === "revise") setDrafts((previous) => {
            if (previous[command.id]?.text !== command.text) return previous;
            const next = { ...previous }; delete next[command.id]; return next;
          });
        } catch (cause) {
          if (alive.current && owner.current.generation === generation) { setNeedsRead(true); setError(`${String(cause)} · ${t("instructions.noReplay")}`); }
          // 保留草稿及原错误/未知锁，结束旧确认；不把拒绝Promise泄到全局或让用户重放。
        } finally { if (controller.current === abort) controller.current = null; writing.current = false; if (alive.current) { setBusy(false); setLoading(false); } }
      } });
    confirmations.current.add(confirmation);
  };
  const disabled = busy || loading || needsRead || !connected || !workspace;
  const entries = (snapshot?.entries ?? []).filter((entry) => !query || [entry.id, entry.text, entry.actor, entry.status].some((item) => item.toLowerCase().includes(query.toLowerCase())));
  const currentPage = Math.max(1, Math.min(page, Math.ceil(entries.length / 12) || 1));
  return <section data-testid="instruction-memory-panel" style={{ minWidth: 0, padding: 8, overflowWrap: "anywhere" }}>
    <Collapse activeKey={open ? ["instructions"] : []} onChange={(keys) => setOpen(keys.includes("instructions"))} items={[{ key: "instructions", label: t("instructions.title"), children: <>
      <p>{t("instructions.hint")}</p>
      {!workspace && <Alert type="warning" title={t("instructions.workspace")} />}
      {!connected && <Alert type="warning" title={t("instructions.disconnected")} />}
      {error && <Alert type="error" title={error} />}{needsRead && <Alert type="warning" title={t("instructions.noReplay")} />}
      <Button aria-label={t("instructions.refresh")} loading={loading} disabled={busy || !workspace || !connected} onClick={() => void load(true)}>{t("instructions.refresh")}</Button>
      {snapshot && <>
        <p><Tag>{t(snapshot.enabled ? "instructions.enabled" : "instructions.disabled")}</Tag>{snapshot.closed && <Tag>{t("instructions.closed")}</Tag>}{sessionId} · revision {snapshot.revision}<br />{t("instructions.taskRef")}: {snapshot.taskRef}</p>
        {(snapshot.needsReconcile || snapshot.closed) && <><Alert type="warning" title={t("instructions.reconcileHint")} />
          <Button disabled={disabled || !snapshot.enabled} onClick={() => confirm(snapshot, { action: "reconcile", inputHead: snapshot.inputHead, keepIds: keep, keepInputIds: keepInputs })}>{t("instructions.reconcile")}</Button></>}
        <Input aria-label={t("instructions.title")} value={query} onChange={(event) => { setQuery(event.target.value); setPage(1); }} style={{ marginBlock: 8 }} />
        {!entries.length && <p>{t("instructions.empty")}</p>}
        {entries.slice((currentPage - 1) * 12, currentPage * 12).map((entry) => <Card key={entry.id} size="small" data-instruction-id={entry.id} style={{ marginBottom: 8 }}>
          <Tag>{t(`instructions.${entry.status}`)}</Tag><Tag>{t(`instructions.${entry.scope.kind}`)}</Tag>{entry.pinned && <Tag>{t("instructions.pinned")}</Tag>}
          <p style={{ whiteSpace: "pre-wrap" }}>{entry.text}</p><p>{entry.id} · revision {entry.revision}<br />{t("instructions.actor")}: {entry.actor}{entry.scope.kind === "task" && <><br />{entry.scope.taskRef}</>}</p>
          {(snapshot.needsReconcile || snapshot.closed) && <Checkbox disabled={disabled} checked={keep.includes(entry.id)} onChange={(event) => setKeep((previous) => event.target.checked ? [...previous, entry.id] : previous.filter((id) => id !== entry.id))}>{t("instructions.keep")}</Checkbox>}
          <div style={{ display: "flex", flexWrap: "wrap", gap: 6, marginBlock: 8 }}>
            {entry.sources.map((ref) => <Button key={`${ref.messageId}:${ref.start}`} disabled={disabled} onClick={() => setSource(snapshot.sources.find((input) => input.messageId === ref.messageId) ?? null)}>{t("instructions.source")} · {ref.messageId.slice(0, 8)} [{ref.start}, {ref.end})</Button>)}
            <Button aria-label={t(entry.pinned ? "instructions.unpin" : "instructions.pin")} disabled={disabled} onClick={() => confirm(snapshot, { action: entry.pinned ? "unpin" : "pin", id: entry.id })}>{t(entry.pinned ? "instructions.unpin" : "instructions.pin")}</Button>
            <Button aria-label={t(["active", "clarification"].includes(entry.status) ? "instructions.revoke" : "instructions.restore")} disabled={disabled} onClick={() => confirm(snapshot, { action: ["active", "clarification"].includes(entry.status) ? "revoke" : "restore", id: entry.id })}>{t(["active", "clarification"].includes(entry.status) ? "instructions.revoke" : "instructions.restore")}</Button>
          </div>
          <Input.TextArea aria-label={`${t("instructions.draft")} ${entry.id}`} disabled={busy} value={drafts[entry.id]?.text ?? entry.text} autoSize={{ minRows: 2, maxRows: 6 }}
            onChange={(event) => setDrafts((previous) => ({ ...previous, [entry.id]: { text: event.target.value, revision: previous[entry.id]?.revision ?? snapshot.revision } }))} />
          {drafts[entry.id] && drafts[entry.id].revision !== snapshot.revision && <Button disabled={disabled} onClick={() => setDrafts((previous) => ({ ...previous, [entry.id]: { ...previous[entry.id], revision: snapshot.revision } }))}>{t("instructions.reviewDraft")}</Button>}
          <Button disabled={disabled || !drafts[entry.id]?.text.trim() || drafts[entry.id]?.revision !== snapshot.revision || drafts[entry.id]?.text === entry.text}
            onClick={() => confirm(snapshot, { action: "revise", id: entry.id, text: drafts[entry.id].text })}>{t("instructions.revise")}</Button>
        </Card>)}
        <Pagination size="small" current={currentPage} total={entries.length} pageSize={12} showSizeChanger={false} onChange={setPage} />
        <Collapse style={{ marginBlock: 8 }} items={[{ key: "pending", label: t("instructions.pending"), children: snapshot.pendingInputs.map((input) => <Card size="small" key={input.messageId}>
          <p>{input.messageId} · {input.taskRef} · {input.attempt ?? "—"}</p><pre style={{ whiteSpace: "pre-wrap", fontFamily: "inherit" }}>{input.text}</pre>
          <Button disabled={disabled} onClick={() => confirm(snapshot, { action: "discard_input", messageId: input.messageId })}>{t("instructions.discardInput")}</Button>
          {(snapshot.needsReconcile || snapshot.closed) && <Checkbox disabled={disabled} checked={keepInputs.includes(input.messageId)} onChange={(event) => setKeepInputs((previous) => event.target.checked ? [...previous, input.messageId] : previous.filter((id) => id !== input.messageId))}>{t("instructions.keep")}</Checkbox>}
        </Card>) }, { key: "history", label: t("instructions.history"), children: snapshot.history.slice().reverse().map((event) => <p key={event.id}>{event.at} · revision {event.revision}<br />{event.action} · {event.actor}<br />{event.ids.join(", ")}</p>) }]} />
        <div style={{ display: "flex", flexWrap: "wrap", gap: 6 }}>
          <Input aria-label={t("instructions.taskRef")} value={taskRef} onChange={(event) => setTaskRef(event.target.value)} style={{ flex: "1 1 200px", minWidth: 0 }} />
          <Button disabled={disabled || !/^[A-Za-z0-9_:-]{1,128}$/.test(taskRef)} onClick={() => confirm(snapshot, { action: "begin_task", taskRef })}>{t("instructions.begin_task")}</Button>
          <Button disabled={disabled || snapshot.closed} onClick={() => confirm(snapshot, { action: "end_task", taskRef: snapshot.taskRef })}>{t("instructions.end_task")}</Button>
          <Button disabled={disabled || snapshot.closed} onClick={() => confirm(snapshot, { action: "close_session" })}>{t("instructions.close_session")}</Button>
        </div>
      </>}
    </> }]} />
    <Drawer open={!!source} title={t("instructions.source")} onClose={() => setSource(null)} width="min(800px, 100vw)">
      {source && <><p>{source.messageId}<br />{source.sourceVersion}<br />{source.authority.actor} · {source.taskRef}</p><pre style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}>{source.text}</pre></>}
    </Drawer>
  </section>;
}
