import { useEffect, useRef, useState } from "react";
import { Alert, Button, Card, Drawer, Input, Modal, Pagination, Select, Space, Tag } from "antd";
import type { MediaAction, MediaApi, MediaArtifact, MediaCommand, MediaInventory, MediaRecord } from "../api/media";
import type { Translate } from "../translate";

type Binding = { api: MediaApi; session: string; workspace: string; identity: string };
type Draft = { requestId: string; path: string; connector: string; target: string; action: MediaAction; caption: string };
const freshDraft = (): Draft => ({ requestId: globalThis.crypto?.randomUUID?.() ?? "", path: "", connector: "", target: "", action: "publish", caption: "" });

/** Opening freezes the source. Reads and reconnects never submit a decision. */
export function MediaDeliveryPanel({ api, sessionId, workspace, connected, refreshVersion, t }: {
  api: MediaApi; sessionId: string; workspace: string; connected: boolean; refreshVersion: number; t: Translate;
}) {
  const [binding, setBinding] = useState<Binding | null>(null);
  const [snapshot, setSnapshot] = useState<MediaInventory | null>(null);
  const [drafts, setDrafts] = useState<Record<string, Draft>>({});
  const [busy, setBusy] = useState(false); const [loading, setLoading] = useState(false); const [needsRead, setNeedsRead] = useState(false);
  const [error, setError] = useState(""); const [page, setPage] = useState(1);
  const [preview, setPreview] = useState<{ artifact: MediaArtifact; url: string } | null>(null);
  const sequence = useRef(0); const alive = useRef(true); const writing = useRef(false); const controller = useRef<AbortController | null>(null);
  const connections = useRef(new WeakMap<MediaApi, number>()); const connectionSequence = useRef(0);
  const confirmations = useRef(new Set<{ destroy: () => void }>()); const blobUrl = useRef<string | null>(null);
  const latest = useRef({ binding, snapshot, connected, needsRead, api, refreshVersion }); latest.current = { binding, snapshot, connected, needsRead, api, refreshVersion };
  const dismiss = () => { confirmations.current.forEach((item) => item.destroy()); confirmations.current.clear(); };
  const clearPreview = () => { if (blobUrl.current) URL.revokeObjectURL(blobUrl.current); blobUrl.current = null; setPreview(null); };
  useEffect(() => { alive.current = true; return () => {
    alive.current = false; sequence.current += 1; controller.current?.abort(); dismiss();
    if (blobUrl.current) URL.revokeObjectURL(blobUrl.current);
  }; }, []);
  useEffect(() => {
    if (!connected || binding && binding.api !== api) {
      sequence.current += 1; controller.current?.abort(); dismiss(); clearPreview(); setNeedsRead(true); setLoading(false);
    }
  }, [connected, api, binding]);
  useEffect(() => {
    dismiss();
    if (binding) {
      sequence.current += 1; controller.current?.abort(); clearPreview(); setNeedsRead(true); setLoading(false);
    }
  }, [refreshVersion]);
  const current = (frozen: Binding, seq: number, version: number) => alive.current && sequence.current === seq && latest.current.binding === frozen
    && latest.current.api === frozen.api && latest.current.connected && latest.current.refreshVersion === version;
  const load = async (frozen: Binding) => {
    if (writing.current || !connected || frozen.api !== api) return;
    dismiss(); clearPreview(); const seq = ++sequence.current; const version = latest.current.refreshVersion;
    const abort = new AbortController(); controller.current?.abort(); controller.current = abort; setLoading(true);
    try {
      const result = await frozen.api.list(frozen.workspace, frozen.session, abort.signal);
      if (!current(frozen, seq, version)) return;
      setSnapshot(result); setNeedsRead(false); setError("");
    } catch (cause) { if (current(frozen, seq, version)) { setError(String(cause)); setNeedsRead(true); } }
    finally { if (current(frozen, seq, version)) setLoading(false); if (controller.current === abort) controller.current = null; }
  };
  const open = () => {
    if (!connected || !workspace) return;
    let connection = connections.current.get(api);
    if (connection === undefined) { connection = ++connectionSequence.current; connections.current.set(api, connection); }
    const frozen = { api, session: sessionId, workspace, identity: `${connection}\u0000${sessionId}\u0000${workspace}` };
    sequence.current += 1; setBinding(frozen); latest.current.binding = frozen; setSnapshot(null); setPage(1); setError(""); setNeedsRead(true);
    setDrafts((previous) => previous[frozen.identity] ? previous : { ...previous, [frozen.identity]: freshDraft() });
    void load(frozen);
  };
  const close = () => { sequence.current += 1; controller.current?.abort(); dismiss(); clearPreview(); setBinding(null); setSnapshot(null); };
  const draft = binding ? drafts[binding.identity] ?? freshDraft() : freshDraft();
  const updateDraft = (change: Partial<Draft>) => { if (binding) setDrafts((previous) => ({ ...previous, [binding.identity]: { ...draft, ...change } })); };
  const disabled = busy || loading || needsRead || !connected || !binding || binding.api !== api;
  const closed = snapshot?.status.admissionClosed !== false;
  const connector = snapshot?.connectors.find((item) => item.id === draft.connector);
  const proposalArtifact = snapshot?.artifacts.find((item) => item.status === "registered_not_revalidated" && item.artifact.path === draft.path);
  const propose = () => {
    if (!snapshot || !binding || proposalArtifact?.status !== "registered_not_revalidated" || !connector) return;
    const target = connector.targets.find((item) => JSON.stringify([item.accountRef, item.targetRef]) === draft.target);
    if (!target || !proposalArtifact.artifact.taskId) return;
    confirm({ op: "propose", request: { requestId: draft.requestId, taskId: proposalArtifact.artifact.taskId, path: draft.path,
      connectorId: connector.id, ...target, action: draft.action, caption: draft.caption } });
  };
  const confirm = (command: MediaCommand, record?: MediaRecord) => {
    if (!binding || !snapshot || disabled) return;
    const frozen = binding; const before = snapshot; const seq = sequence.current; const version = refreshVersion;
    const dialog = Modal.confirm({ title: t("media.confirm"), width: 720,
      content: <div style={{ overflowWrap: "anywhere" }}><p>{frozen.session}<br />{frozen.workspace}</p><p>{t("media.confirmHint")}</p>
        <pre style={{ whiteSpace: "pre-wrap", maxHeight: 320, overflow: "auto" }}>{JSON.stringify({ command, ...(record ? { record } : {}) }, null, 2)}</pre></div>,
      afterClose: () => confirmations.current.delete(dialog),
      onOk: async () => {
        if (!alive.current || latest.current.binding !== frozen || latest.current.api !== frozen.api || writing.current) return;
        if (!current(frozen, seq, version) || latest.current.needsRead || latest.current.snapshot !== before) {
          setNeedsRead(true); setError(t("media.changed")); return;
        }
        writing.current = true; setBusy(true); clearPreview(); const abort = new AbortController(); controller.current = abort;
        try {
          const result = await frozen.api.command(frozen.workspace, frozen.session, command, abort.signal);
          if (!current(frozen, seq, version)) return;
          const deliveries = [...before.deliveries.filter((item) => item.id !== result.id), result];
          setSnapshot({ ...before, deliveries }); setNeedsRead(true); setError("");
        } catch (cause) {
          if (alive.current && latest.current.binding === frozen) { setNeedsRead(true); setError(`${String(cause)} · ${t("media.noReplay")}`); }
          // 原错误/草稿/重读锁已保留；结束旧确认，不让静态Modal把拒绝变成全局rejection或重放入口。
        } finally { writing.current = false; if (alive.current) setBusy(false); if (controller.current === abort) controller.current = null; }
      },
    });
    confirmations.current.add(dialog);
  };
  const readPreview = async (path: string) => {
    if (!binding || disabled) return;
    const frozen = binding; const seq = ++sequence.current; const version = latest.current.refreshVersion; dismiss(); clearPreview(); setLoading(true);
    const abort = new AbortController(); controller.current = abort;
    try {
      const result = await frozen.api.preview(frozen.workspace, frozen.session, path, abort.signal);
      if (!current(frozen, seq, version)) return;
      const url = URL.createObjectURL(result.blob); blobUrl.current = url; setPreview({ artifact: result.artifact, url }); setError("");
    } catch (cause) { if (current(frozen, seq, version)) { setError(String(cause)); setNeedsRead(true); } }
    finally { if (current(frozen, seq, version)) setLoading(false); if (controller.current === abort) controller.current = null; }
  };
  const deliveries = snapshot?.deliveries ?? [];
  return <section data-testid="media-delivery-panel" style={{ padding: 8, minWidth: 0 }}>
    <Button disabled={!connected || !workspace || busy} onClick={open}>{t("media.open")}</Button>
    <Drawer open={!!binding} onClose={close} title={t("media.title")} width="min(860px, 100vw)" destroyOnHidden={false}>
      {binding && <div style={{ minWidth: 0, overflowWrap: "anywhere" }}>
        <p>{t("media.frozen")}<br />{binding.session}<br />{binding.workspace}</p><p>{t("media.hint")}</p>
        {(!connected || binding.api !== api) && <Alert type="warning" title={t("media.offline")} />}
        {error && <Alert type="error" title={error} />}{needsRead && <Alert type="warning" title={t("media.noReplay")} />}
        <Button aria-label={t("media.refresh")} loading={loading} disabled={busy || !connected || binding.api !== api} onClick={() => void load(binding)}>{t("media.refresh")}</Button>
        {snapshot && <>
          {closed && <Alert type="warning" title={t("media.closed")} />}
          <p>{t("media.task")}: {snapshot.status.taskId ?? "—"}</p>
          {!snapshot.artifacts.length && <p>{t("media.empty")}</p>}
          {snapshot.artifacts.map((item) => {
            const path = item.status === "registered_not_revalidated" ? item.artifact.path : item.path;
            return <Card size="small" key={path} style={{ marginBlock: 8 }}><p>{path}</p>
              {item.status === "registered_not_revalidated" && <p>{item.artifact.kind} · {item.artifact.bytes} bytes<br />SHA-256 {item.artifact.sha256}<br />{item.artifact.validation}</p>}
              <Button disabled={disabled} onClick={() => void readPreview(path)}>{t("media.preview")}</Button></Card>;
          })}
          {preview && <Card size="small"><p>{preview.artifact.path}</p>
            {preview.artifact.kind === "image" && ["image/png", "image/jpeg"].includes(preview.artifact.mimeType) && <img src={preview.url} alt={preview.artifact.path} style={{ maxWidth: "100%", maxHeight: 360 }} />}
            {preview.artifact.kind === "audio" && <audio controls preload="none" src={preview.url} style={{ maxWidth: "100%" }} />}
            {preview.artifact.kind === "video" && <video controls preload="none" src={preview.url} style={{ maxWidth: "100%", maxHeight: 360 }} />}
            <p>{t("media.notPlayed")}</p><a href={preview.url} download={preview.artifact.path.split("/").pop()}>{t("media.download")}</a></Card>}
          {!snapshot.connectors.length && <Alert type="info" title={t("media.missing")} />}
          <Card size="small" style={{ marginBlock: 12 }}>
            <p>{t("media.request")}: {draft.requestId}</p>
            <Space orientation="vertical" style={{ width: "100%" }}>
              <Select aria-label={t("media.artifact")} style={{ width: "100%" }} value={draft.path || undefined} disabled={disabled || closed} onChange={(path) => updateDraft({ path })}
                options={snapshot.artifacts.filter((item) => item.status === "registered_not_revalidated" && item.artifact.taskId === snapshot.status.taskId).map((item) => item.status === "registered_not_revalidated" ? { value: item.artifact.path, label: item.artifact.path } : { value: "", label: "" })} />
              <Select aria-label={t("media.connector")} style={{ width: "100%" }} value={draft.connector || undefined} disabled={disabled || closed} onChange={(value) => updateDraft({ connector: value, target: "" })}
                options={snapshot.connectors.map((item) => ({ value: item.id, label: `${item.displayName} · ${item.status}` }))} />
              <Select aria-label={t("media.target")} style={{ width: "100%" }} value={draft.target || undefined} disabled={disabled || closed} onChange={(target) => updateDraft({ target })}
                options={connector?.targets.map((item) => ({ value: JSON.stringify([item.accountRef, item.targetRef]), label: `${item.accountRef} → ${item.targetRef}` })) ?? []} />
              <Select aria-label={t("media.action")} value={draft.action} disabled={disabled || closed} onChange={(action) => updateDraft({ action })}
                options={connector?.actions.map((value) => ({ value, label: value })) ?? []} />
              <Input.TextArea aria-label={t("media.caption")} value={draft.caption} maxLength={8192} disabled={busy} onChange={(event) => updateDraft({ caption: event.target.value })} autoSize={{ minRows: 2, maxRows: 6 }} />
              <Button disabled={disabled || closed || snapshot.status.taskStopped || !draft.path || !draft.target || !draft.requestId || !connector?.actions.includes(draft.action)} onClick={propose}>{t("media.propose")}</Button>
              <Button disabled={busy} onClick={() => updateDraft(freshDraft())}>{t("media.newDraft")}</Button>
            </Space>
          </Card>
          {deliveries.slice((page - 1) * 8, page * 8).map((record) => <Card key={record.id} size="small" style={{ marginBlock: 8 }} data-media-id={record.id}>
            <Tag>{t(`media.${record.state}`)}</Tag><p>{record.artifact.path}<br />{record.connectorId} · {record.accountRef} → {record.targetRef}<br />{record.action} · {record.taskId} · revision {record.revision}</p>
            <p style={{ whiteSpace: "pre-wrap" }}>{record.caption}</p><p>SHA-256 {record.artifact.sha256}<br />{record.fingerprint}</p>
            {record.obstacle && <p>{record.obstacle}</p>}{record.remoteId && <p>{record.remoteId}</p>}
            <Space wrap>
              {["awaiting_user_confirmation", "approved", "blocked"].includes(record.state) && (["approve", "waive_for_this_task", "reject"] as const).map((decision) => <Button key={decision} disabled={disabled || closed || snapshot.status.taskStopped} onClick={() => confirm({ op: "decide", id: record.id, revision: record.revision, fingerprint: record.fingerprint, decision }, record)}>{t(decision === "waive_for_this_task" ? "media.waive" : `media.${decision}`)}</Button>)}
              {record.state === "approved" && <Button danger disabled={disabled || closed || snapshot.status.taskStopped} onClick={() => confirm({ op: "dispatch", id: record.id, revision: record.revision }, record)}>{t("media.dispatch")}</Button>}
              {record.state === "needs_verification" && <Button disabled={disabled} onClick={() => confirm({ op: "verify", id: record.id }, record)}>{t("media.verify")}</Button>}
            </Space>
          </Card>)}
          <Pagination size="small" current={page} total={deliveries.length} pageSize={8} showSizeChanger={false} onChange={setPage} />
        </>}
      </div>}
    </Drawer>
  </section>;
}
