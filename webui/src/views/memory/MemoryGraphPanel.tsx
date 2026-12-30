/** 有界真实实体/断言邻域；同一响应提供SVG和完整键盘清单，不伪造旧entry连线。 */
import React, { useEffect, useMemo, useRef, useState } from "react";
import { Button, Card, Checkbox, Drawer, Input, List, Modal, Space, Tag, message } from "antd";
import { ReloadOutlined } from "@ant-design/icons";
import { memoryForTarget, type MemoryGraphAssertion, type MemoryGraphNodeRef, type MemoryGraphStatus } from "../../api/memory";
import { ReadState } from "../../components/PageState";
import { useReadResource } from "../../hooks/useReadResource";
import { useT, type TKey } from "../../i18n/core";
import "./MemoryGraphPanel.css";
import { MemoryGraphEditDialog, type MemoryGraphEditSelection } from "./MemoryGraphEditDialog";
import type { MemoryGraphCommitReceipt, MemoryGraphNeighborhood, MemoryGraphRelation } from "../../api/memory";
import { useUnsavedChanges } from "../../settingsNavigation";
import { MemoryGraphSourceDetail } from "./MemoryGraphSourceDetail";
import { MemoryGraphMigrationPanel } from "./MemoryGraphMigrationPanel";
import { MemoryGraphScopeRepairPanel } from "./MemoryGraphScopeRepairPanel";

const statusKeys: Record<MemoryGraphStatus, TKey> = { active: "memoryGraph.active", pending: "memoryGraph.pending", inferred: "memoryGraph.inferred",
  disputed: "memoryGraph.disputed", superseded: "memoryGraph.superseded", forgotten: "memoryGraph.forgotten" };

export function MemoryGraphPanel({ target, sourceVersion }: { target: string; sourceVersion: number }) {
  const t = useT(); const api = useMemo(() => memoryForTarget(target), [target]);
  const [draft, setDraft] = useState(""); const [search, setSearch] = useState("");
  const [includeInactive, setIncludeInactive] = useState(false);
  const [seed, setSeed] = useState<MemoryGraphNodeRef>(); const [selected, setSelected] = useState<MemoryGraphNodeRef | { kind: "relation"; id: string }>();
  const [edit, setEdit] = useState<{ selection: MemoryGraphEditSelection; target: string; revision: number; neighborhood: MemoryGraphNeighborhood }>();
  const [lastCommit, setLastCommit] = useState<MemoryGraphCommitReceipt>();
  const [sourceDetail, setSourceDetail] = useState<{ target: string; id: string; version: number }>();
  const [undoPending, setUndoPending] = useState(false);
  const [managementPending, setManagementPending] = useState(false); const managementLock = useRef(false);
  const alive = useRef(true); useEffect(() => { alive.current = true; return () => { alive.current = false; }; }, []);
  const undoLock = useRef(false); const attemptedUndo = useRef(new Set<string>());
  useUnsavedChanges(undoPending || managementPending, undoPending || managementPending);
  const resource = useReadResource(`memory-graph:${target}:${sourceVersion}:${search}:${seed?.kind}:${seed?.id}:${includeInactive}`,
    () => api.memoryGraph({ q: search || undefined, seed, includeInactive }));
  const processing = useReadResource(`memory-graph-status:${target}:${sourceVersion}`, () => api.memoryGraphStatus());
  const response = resource.data; const data = response?.graph?.neighborhood;
  const entities = data?.entities ?? []; const assertions = data?.assertions ?? [];
  const labels = new Map(entities.map((entry) => [entry.id, entry.label]));
  const summary = (assertion: MemoryGraphAssertion) => `${labels.get(assertion.subject) ?? assertion.subject} · ${assertion.predicate} · ${assertion.object.kind === "entity" ? labels.get(assertion.object.entityId) ?? assertion.object.entityId : assertion.object.value}`;
  const record = selected?.kind === "entity" ? entities.find((entry) => entry.id === selected.id)
    : selected?.kind === "assertion" ? assertions.find((entry) => entry.id === selected.id)
      : selected?.kind === "relation" ? data?.relations.find((entry) => entry.id === selected.id) : undefined;
  const relationSummary = (relation: MemoryGraphRelation) => `${relation.from.id} · ${relation.kind} → ${relation.to.id}`;
  const positions = new Map(entities.map((entry, index) => [entry.id, { x: (index % 4) * 205 + 20, y: Math.floor(index / 4) * 84 + 20 }]));
  useEffect(() => { setSelected(undefined); }, [target, search, seed?.id, seed?.kind, sourceVersion]);
  const unavailable = response?.state === "unsupported" ? t("memoryGraph.unsupported")
    : response?.state === "file_mode" ? t("memoryGraph.fileMode") : response?.state === "source_only" ? t("memoryGraph.sourceOnly") : null;
  const interactive = !resource.loading && !resource.error;
  const canEdit = interactive && !managementPending && !undoPending && response?.readOnly === false && response.managementCapabilities?.edit === true && Boolean(response.graph);
  const openEdit = (selection: MemoryGraphEditSelection) => {
    if (canEdit && response?.graph && data) setEdit({ selection, target, revision: response.graph.revision, neighborhood: data });
  };
  const saved = (receipt: MemoryGraphCommitReceipt) => {
    if (!alive.current) return;
    setEdit(undefined); setSelected(undefined); setLastCommit(receipt); message.success(t("memoryGraph.saved")); void resource.refresh(); void processing.refresh();
  };
  const undo = () => {
    if (!lastCommit || !canEdit || edit || undoPending || lastCommit.revision !== response?.graph?.revision) return;
    const frozen = { target, receipt: lastCommit };
    Modal.confirm({ title: t("memoryGraph.undo"), content: `${t("memoryGraph.editConsequences")} ${frozen.receipt.changeId}`,
      onOk: async () => {
        if (!alive.current || undoLock.current || managementLock.current || attemptedUndo.current.has(frozen.receipt.changeId)) return;
        undoLock.current = true; attemptedUndo.current.add(frozen.receipt.changeId); setUndoPending(true);
        try { saved(await memoryForTarget(frozen.target).editMemoryGraph(frozen.receipt.revision, { action: "undo", changeId: frozen.receipt.changeId })); }
        catch (error) { if (alive.current) { setLastCommit(undefined); message.error(`${String(error)} ${t("memoryGraph.draftKept")}`); } }
        finally { undoLock.current = false; if (alive.current) setUndoPending(false); }
      },
    });
  };
  const manage = (action: "reopen" | "export") => {
    const frozenApi = api;
    Modal.confirm({ title: t(action === "reopen" ? "memoryGraph.reopen" : "memoryGraph.export"),
      content: t(action === "reopen" ? "memoryGraph.reopenConfirm" : "memoryGraph.exportConfirm"),
      onOk: async () => {
        if (managementLock.current || undoLock.current || !alive.current) return;
        managementLock.current = true; setManagementPending(true);
        try {
          if (action === "reopen") { await frozenApi.reopenMemoryGraph(); if (alive.current) await Promise.all([resource.refresh(), processing.refresh()]); }
          else {
            const blob = await frozenApi.exportMemoryGraph();
            if (alive.current) {
              const url = URL.createObjectURL(blob); const link = document.createElement("a");
              link.href = url; link.download = "memory-graph-backup.json"; link.click();
              window.setTimeout(() => URL.revokeObjectURL(url), 1000);
            }
          }
        } catch (error) { if (alive.current) message.error(String(error)); }
        finally { managementLock.current = false; if (alive.current) setManagementPending(false); }
      },
    });
  };
  return <Card size="small" className="memory-card memory-graph-panel" title={t("memoryGraph.neighborhood")}
    extra={<Button aria-label={t("common.refresh")} size="small" icon={<ReloadOutlined />} loading={resource.loading || processing.loading}
      onClick={() => { void resource.refresh(); void processing.refresh(); }}>{t("common.refresh")}</Button>}>
    <p role="note" className="pane-hint">{t("memoryGraph.readOnly")}</p>
    <ReadState loading={processing.loading} hasData={Boolean(processing.data)} error={processing.error} onRetry={() => void processing.refresh()} />
    {processing.data && <p role="status" className="pane-hint">{t("memoryGraph.processingCounts", { ...processing.data })}</p>}
    <p className="pane-hint">{t("memoryGraph.processingBoundary")}</p>
    <MemoryGraphMigrationPanel target={target} available={interactive && response?.managementCapabilities?.migration === true} />
    <MemoryGraphScopeRepairPanel target={target} sourceVersion={sourceVersion}
      available={interactive && response?.managementCapabilities?.scopeRepair === true && !managementPending && !undoPending && !edit}
      onCommitted={() => { setLastCommit(undefined); void resource.refresh(); void processing.refresh(); }} />
    <Space wrap>
      <Button disabled={managementPending || undoPending || Boolean(edit)} onClick={() => manage("reopen")}>{t("memoryGraph.reopen")}</Button>
      <Button disabled={managementPending || undoPending || Boolean(edit) || !interactive || response?.state !== "ready"} onClick={() => manage("export")}>{t("memoryGraph.export")}</Button>
    </Space>
    {lastCommit && <Button disabled={!canEdit || Boolean(edit) || undoPending || response?.graph?.revision !== lastCommit.revision} loading={undoPending} onClick={undo}>{t("memoryGraph.undo")}</Button>}
    <Input.Search aria-label={t("memoryGraph.search")} placeholder={t("memoryGraph.search")} value={draft} maxLength={256}
      onChange={(event) => setDraft(event.target.value)} onSearch={(query) => { setSeed(undefined); setSearch(query.trim()); }} allowClear />
    <Checkbox checked={includeInactive} onChange={(event) => setIncludeInactive(event.target.checked)}>{t("memoryGraph.includeInactive")}</Checkbox>
    <ReadState loading={resource.loading} hasData={Boolean(response)} error={resource.error} onRetry={() => void resource.refresh()} />
    {unavailable && <p className="pane-hint" role="status">{unavailable}</p>}
    {data && <>
      <p className="pane-hint" role="status">{t("memoryGraph.counts", { entities: entities.length, assertions: assertions.length, sources: data.sources.length })}
        {data.truncated && ` · ${t("memoryGraph.truncated")}`}</p>
      {!entities.length && <p className="pane-hint">{search || seed ? t("memoryGraph.empty") : t("memoryGraph.startSearch")}</p>}
      {entities.length > 0 && <div className="memory-graph-canvas" aria-label={t("memoryGraph.canvas")}>
        <svg width="840" height={Math.max(120, Math.ceil(entities.length / 4) * 84 + 10)} role="img" aria-label={t("memoryGraph.canvas")}>
          {assertions.map((assertion) => {
            const from = positions.get(assertion.subject); const to = assertion.object.kind === "entity" ? positions.get(assertion.object.entityId) : undefined;
            return from && to ? <line key={assertion.id} data-assertion-id={assertion.id} x1={from.x + 86} y1={from.y + 25} x2={to.x + 86} y2={to.y + 25} className="memory-graph-edge"><title>{summary(assertion)}</title></line> : null;
          })}
          {entities.map((entity) => {
            const point = positions.get(entity.id)!;
            return <g key={entity.id} data-entity-id={entity.id} role="button" tabIndex={interactive ? 0 : -1} aria-label={entity.label}
              aria-disabled={!interactive} onClick={() => interactive && setSelected({ kind: "entity", id: entity.id })}
              onKeyDown={(event) => { if (interactive && (event.key === "Enter" || event.key === " ")) { event.preventDefault(); setSelected({ kind: "entity", id: entity.id }); } }}>
              <title>{entity.label}</title><rect x={point.x} y={point.y} width="172" height="50" rx="4" className="memory-graph-node" />
              <text x={point.x + 10} y={point.y + 29}>{Array.from(entity.label).slice(0, 13).join("")}{Array.from(entity.label).length > 13 ? "…" : ""}</text>
            </g>;
          })}
        </svg>
      </div>}
      <section aria-label={t("memoryGraph.entityList")}><h3>{t("memoryGraph.entityList")}</h3>
        <List size="small" dataSource={entities} renderItem={(entity) => <List.Item key={entity.id}>
          <Space wrap><Button type="link" disabled={!interactive} onClick={() => setSelected({ kind: "entity", id: entity.id })}>{entity.label}</Button>
            <Tag>{t(statusKeys[entity.status])}</Tag><Button size="small" disabled={!interactive} onClick={() => { setSearch(""); setSeed({ kind: "entity", id: entity.id }); }}>{t("memoryGraph.expand")}</Button></Space>
        </List.Item>} />
      </section>
      <section aria-label={t("memoryGraph.relations")}><h3>{t("memoryGraph.relations")}</h3>
        <List size="small" dataSource={data.relations} renderItem={(relation) => <List.Item key={relation.id}>
          <Space wrap><Button type="link" disabled={!interactive} onClick={() => setSelected({ kind: "relation", id: relation.id })}>{relationSummary(relation)}</Button>
            <Tag>{t(statusKeys[relation.status])}</Tag></Space>
        </List.Item>} />
      </section>
      <section aria-label={t("memoryGraph.factList")}><h3>{t("memoryGraph.factList")}</h3>
        <List size="small" dataSource={assertions} renderItem={(assertion) => <List.Item key={assertion.id}>
          <Space wrap><Button type="link" disabled={!interactive} onClick={() => setSelected({ kind: "assertion", id: assertion.id })}>{summary(assertion)}</Button><Tag>{t(statusKeys[assertion.status])}</Tag></Space>
        </List.Item>} />
      </section>
    </>}
    <Drawer rootClassName="memory-graph-drawer" title={t("memoryGraph.details")} open={Boolean(record)} width={480} onClose={() => setSelected(undefined)}>
      {record && <div className="memory-graph-detail"><h3>{"label" in record ? record.label : "predicate" in record ? summary(record) : relationSummary(record)}</h3>
        <p><Tag>{t(statusKeys[record.status])}</Tag>v{record.revision}</p>
        <Space wrap>
          {("label" in record || "predicate" in record) && <Button disabled={!canEdit} onClick={() => openEdit({ kind: "edit", record })}>{t("memoryGraph.correct")}</Button>}
          <Button disabled={!canEdit} onClick={() => openEdit({ kind: "status", record })}>{t("memoryGraph.changeStatus")}</Button>
          {"label" in record && <>
            <Button disabled={!canEdit} onClick={() => openEdit({ kind: "merge", record })}>{t("memoryGraph.merge")}</Button>
            <Button disabled={!canEdit} onClick={() => openEdit({ kind: "split", record })}>{t("memoryGraph.split")}</Button>
          </>}
          {"predicate" in record && <Button disabled={!canEdit} onClick={() => openEdit({ kind: "relation", record })}>{t("memoryGraph.relationKind")}</Button>}
          <Button danger disabled={!canEdit} onClick={() => openEdit({ kind: record.status === "forgotten" ? "restore" : "forget", record })}>
            {record.status === "forgotten" ? t("memoryGraph.restore") : t("memoryGraph.forget")}
          </Button>
        </Space>
        {"supportCount" in record && <p>{t("memoryGraph.support", { support: record.supportCount, refute: record.refuteCount })}</p>}
        {"validTime" in record && <p>{t("memoryGraph.validTime")}: {record.validTime ? `${record.validTime.fromMs ?? "?"} – ${record.validTime.untilMs ?? "?"}` : t("memoryGraph.unknownTime")}</p>}
        <h4>{t("memoryGraph.sources")}</h4>{record.evidence.map((entry, index) => <section key={`${entry.sourceId}:${index}`}>
          <strong>{data?.sources.find((source) => source.id === entry.sourceId)?.title ?? entry.sourceId} · v{entry.sourceVersion}</strong>
          <p>{entry.stance === "supports" ? t("memoryGraph.supports") : t("memoryGraph.refutes")} · {entry.field} [{entry.startByte}, {entry.endByte}) UTF-8</p><blockquote>{entry.quote}</blockquote>
          <Button size="small" disabled={!interactive} onClick={() => setSourceDetail({ target, id: entry.sourceId, version: entry.sourceVersion })}>{t("memoryGraph.sourceVersion")}</Button>
        </section>)}
      </div>}
    </Drawer>
    {sourceDetail && <MemoryGraphSourceDetail key={`${sourceDetail.target}:${sourceDetail.id}:${sourceDetail.version}`} target={sourceDetail.target}
      sourceId={sourceDetail.id} version={sourceDetail.version} onClose={() => setSourceDetail(undefined)} />}
    {edit && <MemoryGraphEditDialog target={edit.target} revision={edit.revision} selection={edit.selection} neighborhood={edit.neighborhood}
      onClose={() => setEdit(undefined)} onCommitted={saved} onReread={() => void resource.refresh()} />}
  </Card>;
}
