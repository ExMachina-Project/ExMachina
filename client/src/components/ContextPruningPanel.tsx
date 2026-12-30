import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, Button, Card, Collapse, Drawer, Input, Modal, Pagination, Tag } from "antd";
import { isLegacySummary, type ContextPruningApi, type PruneControl, type PruneFragment, type PruneOriginal, type PruneSnapshot } from "../api/contextPruning";
import type { Translate } from "../translate";

function canInspect(fragment?: PruneFragment): boolean {
  return !!fragment && (fragment.originalAvailable || isLegacySummary(fragment.source));
}

/** 仅观察耐久投影；页面打开/事件/重连不治理、不重发用户控制。 */
export function ContextPruningPanel({ api, sessionId, workspace, refreshVersion, connected, t }: {
  api: ContextPruningApi; sessionId: string; workspace: string; refreshVersion: number; connected: boolean; t: Translate;
}) {
  const [open, setOpen] = useState(false); const [snapshot, setSnapshot] = useState<PruneSnapshot | null>(null);
  const [loading, setLoading] = useState(false); const [busy, setBusy] = useState(false); const [error, setError] = useState("");
  const [needsRead, setNeedsRead] = useState(false); const [query, setQuery] = useState(""); const [page, setPage] = useState(1);
  const changedMessage = t("prune.changed");
  const [expanded, setExpanded] = useState<PruneOriginal | null>(null); const [expanding, setExpanding] = useState<string>();
  const alive = useRef(true); const generation = useRef(0); const detailGeneration = useRef(0); const busyRef = useRef(false);
  const identity = `${sessionId}\u0000${workspace}`; const identityRef = useRef({ key: identity, api, generation: 0 });
  if (identityRef.current.key !== identity || identityRef.current.api !== api) identityRef.current = { key: identity, api, generation: identityRef.current.generation + 1 };
  const confirmations = useRef(new Set<{ destroy: () => void }>());
  const writeController = useRef<AbortController | null>(null);
  const readController = useRef<AbortController | null>(null); const detailController = useRef<AbortController | null>(null);
  const latest = useRef({ sessionId, workspace, connected, snapshot, needsRead, refreshVersion });
  latest.current = { sessionId, workspace, connected, snapshot, needsRead, refreshVersion };
  useLayoutEffect(() => { alive.current = true; return () => { alive.current = false; generation.current += 1; detailGeneration.current += 1;
    writeController.current?.abort(); readController.current?.abort(); detailController.current?.abort();
    confirmations.current.forEach((confirmation) => confirmation.destroy()); confirmations.current.clear(); }; }, []);
  useLayoutEffect(() => {
    generation.current += 1; detailGeneration.current += 1; setSnapshot(null); setExpanded(null); setExpanding(undefined);
    setNeedsRead(false); setError(""); setPage(1);
    confirmations.current.forEach((confirmation) => confirmation.destroy()); confirmations.current.clear();
    writeController.current?.abort(); readController.current?.abort(); detailController.current?.abort();
  }, [sessionId, workspace, api]);
  const load = useCallback(async (manual = false) => {
    if (busyRef.current || !workspace || !connected) return;
    const request = ++generation.current; const owner = identityRef.current.generation; setLoading(true);
    const abort = new AbortController(); readController.current?.abort(); readController.current = abort;
    const current = () => alive.current && generation.current === request && owner === identityRef.current.generation && !abort.signal.aborted;
    detailGeneration.current += 1; setExpanded(null); setExpanding(undefined);
    detailController.current?.abort();
    confirmations.current.forEach((confirmation) => confirmation.destroy()); confirmations.current.clear();
    try {
      const result = await api.list(sessionId, workspace, abort.signal);
      if (!current()) return;
      if (latest.current.snapshot && latest.current.snapshot.revision > result.revision) throw new Error(changedMessage);
      setSnapshot(result);
      setError(""); if (manual) setNeedsRead(false);
    } catch (cause) { if (current()) { setError(String(cause)); setNeedsRead(true); } }
    finally { if (current()) setLoading(false); if (readController.current === abort) readController.current = null; }
  }, [api, sessionId, workspace, connected, changedMessage]);
  useLayoutEffect(() => { if (!connected) {
    generation.current += 1; detailGeneration.current += 1; writeController.current?.abort(); readController.current?.abort(); detailController.current?.abort();
    confirmations.current.forEach((confirmation) => confirmation.destroy()); confirmations.current.clear();
    setExpanded(null); setExpanding(undefined); if (latest.current.snapshot || writeController.current) setNeedsRead(true); setLoading(false);
  } }, [connected]);
  useLayoutEffect(() => {
    if (writeController.current) { writeController.current.abort(); setNeedsRead(true); }
    detailGeneration.current += 1; detailController.current?.abort(); setExpanded(null); setExpanding(undefined);
  }, [refreshVersion]);
  useEffect(() => { if (open && connected && !latest.current.needsRead && !busy) void load(); return () => { generation.current += 1; readController.current?.abort(); }; }, [open, connected, refreshVersion, load, busy]);
  const commit = async (frozen: PruneSnapshot, command: PruneControl, confirmationGeneration: number, confirmationOwner: number, eventVersion: number) => {
    const current = latest.current;
    if (!alive.current || confirmationOwner !== identityRef.current.generation || busyRef.current) return;
    if (!current.connected || current.needsRead || frozen.storageUnconfirmed || !frozen.enabled
      || confirmationGeneration !== generation.current || current.sessionId !== frozen.sessionId
      || current.workspace !== workspace || current.snapshot !== frozen || current.refreshVersion !== eventVersion) {
      setError(changedMessage); setNeedsRead(true); return;
    }
    busyRef.current = true; setBusy(true); generation.current += 1;
    detailGeneration.current += 1; readController.current?.abort(); detailController.current?.abort(); setExpanded(null); setExpanding(undefined);
    const owner = identityRef.current.generation;
    const controller = new AbortController(); writeController.current = controller;
    try {
      const result = await api.control(frozen.sessionId, workspace, frozen.revision, command, controller.signal);
      if (!alive.current || owner !== identityRef.current.generation || latest.current.sessionId !== frozen.sessionId || latest.current.workspace !== workspace) return;
      if (controller.signal.aborted || !latest.current.connected || latest.current.refreshVersion !== eventVersion) { setNeedsRead(true); return; }
      setSnapshot(result); setError(""); setExpanded(null);
    } catch (cause) {
      if (alive.current && owner === identityRef.current.generation) { setNeedsRead(true); setError(`${String(cause)} · ${t("prune.noReplay")}`); }
      // 错误归属原面板；静态Modal的拒绝Promise会产生未处理rejection，不能用它维持旧确认。
    } finally { if (writeController.current === controller) writeController.current = null; busyRef.current = false; if (alive.current) { setBusy(false); setLoading(false); } }
  };
  const confirm = (frozen: PruneSnapshot, command: PruneControl) => {
    const confirmationGeneration = generation.current; const confirmationOwner = identityRef.current.generation; const eventVersion = refreshVersion;
    const confirmation = Modal.confirm({ title: t(`prune.${command.action}`),
      content: `${sessionId} · revision ${frozen.revision} · ${command.action === "undo" ? command.batchId : command.fragmentId}. ${t("prune.restoreHint")}`,
      onOk: () => commit(frozen, command, confirmationGeneration, confirmationOwner, eventVersion), afterClose: () => { confirmations.current.delete(confirmation); } });
    confirmations.current.add(confirmation);
  };
  const expand = async (fragment: string) => {
    if (busyRef.current || !latest.current.connected || latest.current.needsRead || !workspace) return;
    const selected = latest.current.snapshot?.fragments.find((item) => item.source.fragmentId === fragment);
    if (!selected || !canInspect(selected)) return;
    const request = ++detailGeneration.current; const owner = identityRef.current.generation; const before = latest.current.snapshot; const eventVersion = refreshVersion; setExpanding(fragment);
    const abort = new AbortController(); detailController.current?.abort(); detailController.current = abort;
    const current = () => alive.current && request === detailGeneration.current && owner === identityRef.current.generation
      && latest.current.connected && latest.current.refreshVersion === eventVersion && !abort.signal.aborted;
    try {
      const result = await api.show(sessionId, workspace, fragment, abort.signal);
      if (current()) {
        if (!before || before.revision !== result.revision || latest.current.snapshot !== before
          || selected.originalAvailable !== result.originalAvailable || selected.source.sourceRef !== result.fragment.sourceRef
          || selected.source.sourceVersion !== result.fragment.sourceVersion) { setNeedsRead(true); setError(t("prune.changed")); return; }
        setExpanded(result);
      }
    } catch (cause) { if (current()) setError(String(cause)); }
    finally { if (current()) setExpanding(undefined); if (detailController.current === abort) detailController.current = null; }
  };
  const disabled = busy || loading || needsRead || !connected || !workspace || !snapshot?.enabled || snapshot.storageUnconfirmed;
  const fragments = (snapshot?.fragments ?? []).filter((fragment) => !query || [fragment.source.fragmentId, fragment.source.sourceRef,
    fragment.state.decision?.reason ?? "", ...fragment.source.protection].some((value) => value.toLowerCase().includes(query.toLowerCase())));
  const currentPage = Math.max(1, Math.min(page, Math.ceil(fragments.length / 20) || 1));
  return <section data-testid="context-pruning-panel" style={{ minWidth: 0, padding: 8, overflowWrap: "anywhere" }}>
    <Collapse activeKey={open ? ["pruning"] : []} onChange={(keys) => setOpen(keys.includes("pruning"))} items={[{ key: "pruning", label: t("prune.title"), children: <>
      <p>{t("prune.hint")}</p>
      {!workspace && <Alert type="warning" title={t("prune.workspace")} />}
      {!connected && <Alert type="warning" title={t("prune.disconnected")} />}
      {error && <Alert type="error" title={error} />}
      {needsRead && <Alert type="warning" title={t("prune.noReplay")} />}
      <Button aria-label={t("prune.refresh")} disabled={busy || !workspace || !connected} loading={loading} onClick={() => void load(true)}>{t("prune.refresh")}</Button>
      {snapshot && <>
        <p><Tag>{t(snapshot.enabled ? "prune.enabled" : "prune.disabled")}</Tag>{sessionId} · revision {snapshot.revision}</p>
        {snapshot.storageUnconfirmed && <Alert type="error" title={t("prune.storageUnknown")} />}
        <Input aria-label={t("prune.search")} placeholder={t("prune.search")} value={query} onChange={(event) => { setQuery(event.target.value); setPage(1); }} style={{ marginBlock: 8 }} />
        {!fragments.length && <p>{t("prune.empty")}</p>}
        {fragments.slice((currentPage - 1) * 20, currentPage * 20).map((fragment) => <Card key={fragment.source.fragmentId} size="small" style={{ marginBottom: 8 }} data-prune-fragment={fragment.source.fragmentId}>
          {fragment.originalAvailable && <Tag>{t(`prune.${fragment.applied ? fragment.state.decision!.action.action : "keep"}`)}</Tag>}
          {fragment.state.pinned && <Tag>{t("prune.pinned")}</Tag>}{fragment.state.restored && <Tag>{t("prune.restored")}</Tag>}
          <p>{fragment.source.fragmentId}<br />{fragment.source.sourceRef} · {fragment.source.chars} {t("prune.chars")}<br />{fragment.source.sourceVersion}</p>
          {!!fragment.source.protection.length && <p>{t("prune.protection")}: {fragment.source.protection.join(", ")}</p>}
          {fragment.source.supersededBy && <p>{t("prune.replacement")}: {fragment.source.supersededBy}</p>}
          {fragment.state.decision && <p>{t("prune.reason")}: {fragment.state.decision.reason}</p>}
          {fragment.state.decision?.action.action === "summarize" && <><b>{t("prune.summaryLabel")}</b><pre style={{ whiteSpace: "pre-wrap", fontFamily: "inherit" }}>{fragment.state.decision.action.summary}</pre></>}
          {!fragment.originalAvailable && <Alert type="warning" title={t(isLegacySummary(fragment.source) ? "prune.unavailable" : "prune.missingSource")} />}
          <div style={{ display: "flex", flexWrap: "wrap", gap: 6 }}>
            <Button disabled={busy || loading || needsRead || !connected || !canInspect(fragment)} loading={expanding === fragment.source.fragmentId} onClick={() => void expand(fragment.source.fragmentId)}>{t(isLegacySummary(fragment.source) ? "prune.expandLegacy" : "prune.expand")}</Button>
            <Button disabled={disabled || !fragment.originalAvailable} onClick={() => confirm(snapshot, { action: fragment.state.pinned || fragment.state.restored ? "unpin" : "pin", fragmentId: fragment.source.fragmentId })}>{t(fragment.state.pinned || fragment.state.restored ? "prune.unpin" : "prune.pin")}</Button>
            <Button disabled={disabled || !fragment.originalAvailable || fragment.state.restored} onClick={() => confirm(snapshot, { action: "restore", fragmentId: fragment.source.fragmentId })}>{t("prune.restore")}</Button>
          </div>
        </Card>)}
        <Pagination size="small" current={currentPage} total={fragments.length} pageSize={20} showSizeChanger={false} onChange={setPage} style={{ marginBlock: 8 }} />
        <Collapse items={[{ key: "history", label: t("prune.history"), children: snapshot.history.slice().reverse().map((batch) => <Card size="small" key={batch.id} style={{ marginBottom: 8 }}>
          <p>{batch.id} · revision {batch.revision} · {batch.origin}<br />{batch.beforeChars == null || batch.afterChars == null ? t("prune.measureUnknown") : `${batch.beforeChars} → ${batch.afterChars} ${t("prune.chars")}`}</p>
          <p>{batch.changes.map((change) => change.fragmentId).join(", ")}</p>
          <Button disabled={disabled || !batch.changes.length || !["automatic", "model_candidate"].includes(batch.origin)
            || batch.changes.some((change) => !snapshot.fragments.some((item) => item.source.fragmentId === change.fragmentId && item.originalAvailable))}
            onClick={() => confirm(snapshot, { action: "undo", batchId: batch.id })}>{t("prune.undo")}</Button>
        </Card>) }, { key: "usage", label: t("prune.usage"), children: <>
          <p>{t("prune.costHint")}</p>{snapshot.attempts.map((attempt) => <p key={attempt.id}>{attempt.model} · {attempt.status}<br />{attempt.rootExecution}<br />
            {t("prune.tokens", { actual: attempt.actualTokens ?? t("prune.unknown"), reserved: attempt.reservedTokens })}</p>)}
        </> }]} />
      </>}
    </> }]} />
    <Drawer open={!!expanded} title={t(expanded?.originalAvailable ? "prune.original" : "prune.unavailable")} onClose={() => { detailGeneration.current += 1; detailController.current?.abort(); setExpanded(null); setExpanding(undefined); }} width="min(800px, 100vw)">
      {expanded && <><p>{expanded.fragment.sourceRef} · revision {expanded.revision}<br />{expanded.fragment.sourceVersion}</p>
        {!expanded.originalAvailable && <Alert type="warning" title={t("prune.unavailable")} />}
        {expanded.messages.map((message, index) => <pre key={index} style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}>{JSON.stringify(message, null, 2)}</pre>)}
      </>}
    </Drawer>
  </section>;
}
