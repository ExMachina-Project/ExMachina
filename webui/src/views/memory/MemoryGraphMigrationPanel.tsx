/** 每次只提交冻结副本的一批；未知/坏回执保留预检和批次草稿，禁止自动重发。 */
import React, { useEffect, useMemo, useRef, useState } from "react";
import { Alert, Button, InputNumber, Modal, Space, message } from "antd";
import { graphMigrationForTarget, type GraphMigrationCommand } from "../../api/memoryGraphMigration";
import { useReadResource } from "../../hooks/useReadResource";
import { ReadState } from "../../components/PageState";
import { confirmDiscard, useUnsavedChanges } from "../../settingsNavigation";
import { useT } from "../../i18n/core";

export function MemoryGraphMigrationPanel({ target, available }: { target: string; available: boolean }) {
  const t = useT(); const [frozenTarget, setFrozenTarget] = useState<string>();
  // 查询换键、暂不可读或能力撤下不能卸载已打开的草稿/在途请求。
  if (!available && !frozenTarget) return null;
  return <section className="memory-graph-migration">
    <p className="pane-hint">{t("memoryGraph.migrationBoundary")}</p>
    <Button onClick={() => setFrozenTarget(target)} disabled={!available || Boolean(frozenTarget)}>{t("memoryGraph.migrationPreflight")}</Button>
    {frozenTarget && <MigrationWorkspace key={frozenTarget} target={frozenTarget} onClose={() => setFrozenTarget(undefined)} />}
  </section>;
}
function MigrationWorkspace({ target, onClose }: { target: string; onClose: () => void }) {
  const t = useT(); const api = useMemo(() => graphMigrationForTarget(target), [target]);
  const resource = useReadResource(`graph-migration:${target}`, () => api.read());
  const [batchSize, setBatchSize] = useState<number | null>(64);
  const [pending, setPending] = useState(false); const [error, setError] = useState<string>(); const lock = useRef(false);
  const [failed, setFailed] = useState(false); const attempted = useRef(new Set<string>());
  const mounted = useRef(true); useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  const dirty = failed || batchSize !== 64;
  useUnsavedChanges(dirty || pending, pending);
  const current = resource.data; const checkpoint = current?.checkpoint;
  const disabled = pending || failed || resource.loading || Boolean(resource.error) || !current;
  const apply = (action: "accept" | "pause" | "reopen") => {
    if (!current || lock.current || (failed && action !== "reopen")) return;
    const frozen = current; const key = `${frozen.copyId}:${frozen.revision}:${action}`;
    if (attempted.current.has(key)) return;
    const command: GraphMigrationCommand = action === "accept" ? { action, expectedRevision: frozen.revision,
      fingerprint: frozen.preflight.fingerprint, batchSize: batchSize ?? 64, resume: frozen.checkpoint?.state === "paused" }
      : action === "pause" ? { action, expectedRevision: frozen.revision } : { action };
    Modal.confirm({ title: t("memoryGraph.migrationConfirm"), content: `${t("memoryGraph.migrationBoundary")}\n${target} · ${frozen.copyId} · revision ${frozen.revision}`,
      onOk: async () => {
        if (!mounted.current || lock.current || attempted.current.has(key)) return;
        lock.current = true; attempted.current.add(key); setPending(true); if (!failed) setError(undefined);
        try {
          await api.apply(frozen.copyId, command);
          if (mounted.current) { message.success(t("memoryGraph.migrationApplied")); await resource.refresh(); }
        } catch (failure) { if (mounted.current) { setError(String(failure)); setFailed(true); } }
        finally { lock.current = false; if (mounted.current) setPending(false); }
      },
    });
  };
  return <div className="memory-graph-detail">
    <ReadState loading={resource.loading} hasData={Boolean(current)} error={resource.error} onRetry={() => void resource.refresh()} />
    {current && <>
      <p>{target} · {current.copyId} · revision {current.revision}</p>
      <p>{t("memoryGraph.migrationCounts", { ...current.preflight })}</p>
      <p>{t("memoryGraph.migrationFingerprint")}: {current.preflight.fingerprint}</p>
      {checkpoint && <p>{checkpoint.state} · {checkpoint.acceptedSources}/{checkpoint.totalSources} · {checkpoint.acceptedLinks}/{checkpoint.totalLinks}</p>}
      <Space wrap>
        <InputNumber aria-label={t("memoryGraph.migrationBatch")} min={1} max={128} precision={0} value={batchSize} disabled={pending || failed} onChange={setBatchSize} />
        <Button disabled={disabled || !batchSize || !Number.isSafeInteger(batchSize) || batchSize < 1 || batchSize > 128
          || (checkpoint?.state === "complete" && checkpoint.fingerprint === current.preflight.fingerprint)
          || (checkpoint?.state === "running" && checkpoint.fingerprint !== current.preflight.fingerprint)} onClick={() => apply("accept")}>{t(checkpoint?.state === "paused" ? "memoryGraph.migrationResume" : "memoryGraph.migrationAccept")}</Button>
        <Button disabled={disabled || checkpoint?.state !== "running"} onClick={() => apply("pause")}>{t("memoryGraph.migrationPause")}</Button>
        <Button disabled={pending} onClick={() => apply("reopen")}>{t("memoryGraph.migrationReopen")}</Button>
      </Space>
    </>}
    {error && <Alert type="error" message={error} description={t("memoryGraph.draftKept")} />}
    <Space wrap><Button disabled={pending} onClick={() => void resource.refresh()}>{t("memoryGraph.migrationReread")}</Button>
      <Button disabled={pending} onClick={() => confirmDiscard(dirty, onClose)}>{t("common.close")}</Button></Space>
  </div>;
}
