/** 冻结目标和图/记录版本；失败保草稿、禁止重放，不跟随侧栏或新查询自动重基。 */
import React, { useRef, useState } from "react";
import { Alert, Button, Checkbox, Input, InputNumber, Modal, Select, Space } from "antd";
import { memoryForTarget, type MemoryGraphAssertion, type MemoryGraphCommitReceipt, type MemoryGraphEditCommand,
  type MemoryGraphEntity, type MemoryGraphNeighborhood, type MemoryGraphRelation } from "../../api/memory";
import { confirmDiscard, useUnsavedChanges } from "../../settingsNavigation";
import { useT } from "../../i18n/core";

export type MemoryGraphEditKind = "edit" | "merge" | "split" | "forget" | "restore" | "relation" | "status";
export interface MemoryGraphEditSelection { kind: MemoryGraphEditKind; record: MemoryGraphEntity | MemoryGraphAssertion | MemoryGraphRelation }

export function MemoryGraphEditDialog({ target, revision, selection, neighborhood, onClose, onCommitted, onReread }: {
  target: string; revision: number; selection: MemoryGraphEditSelection; neighborhood: MemoryGraphNeighborhood;
  onClose: () => void; onCommitted: (receipt: MemoryGraphCommitReceipt) => void; onReread: () => void;
}) {
  const t = useT();
  const [frozen] = useState(() => ({ target, revision, selection, neighborhood, api: memoryForTarget(target) }));
  const record = frozen.selection.record; const entity = "label" in record; const assertion = "predicate" in record;
  const title = entity ? record.label : assertion ? record.predicate : record.kind;
  const [text, setText] = useState(title);
  const [aliases, setAliases] = useState(entity ? record.aliases.join("\n") : "");
  const [objectKind, setObjectKind] = useState<"entity" | "literal">(assertion ? record.object.kind : "literal");
  const [objectEntity, setObjectEntity] = useState(assertion && record.object.kind === "entity" ? record.object.entityId : "");
  const [objectText, setObjectText] = useState(assertion && record.object.kind === "literal" ? record.object.value : "");
  const [fromMs, setFromMs] = useState<number | null>(assertion ? record.validTime?.fromMs ?? null : null);
  const [untilMs, setUntilMs] = useState<number | null>(assertion ? record.validTime?.untilMs ?? null : null);
  const [status, setStatus] = useState<"active" | "inferred" | "disputed">(record.status === "inferred" || record.status === "disputed" ? record.status : "active");
  const [availableEvidence] = useState(() => {
    const all = [record, ...frozen.neighborhood.assertions, ...frozen.neighborhood.entities, ...frozen.neighborhood.relations].flatMap((entry) => entry.evidence);
    return Array.from(new Map(all.map((entry) => [JSON.stringify(entry), entry])).values()).slice(0, 128);
  });
  const [evidenceKeys, setEvidenceKeys] = useState(() => record.evidence.map((entry) => JSON.stringify(entry)));
  const [otherId, setOtherId] = useState<string>(); const [selectedAssertions, setSelectedAssertions] = useState<string[]>([]);
  const [relationKind, setRelationKind] = useState<"contradicts" | "supersedes">("contradicts");
  const [confirmed, setConfirmed] = useState(false); const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string>(); const [locked, setLocked] = useState(false);
  const pending = useRef(false); const mounted = useRef(true);
  React.useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  useUnsavedChanges(true, saving);
  const cancel = () => { if (!pending.current) confirmDiscard(true, () => { if (!pending.current) onClose(); }); };
  const targetRecord = { id: record.id, expectedRevision: record.revision };
  const mergeTargets = frozen.neighborhood.entities.filter((entry) => entry.id !== record.id);
  const mergeTarget = mergeTargets.find((entry) => entry.id === otherId);
  const entityOptions = mergeTargets.map((entry) => ({ value: entry.id, label: `${entry.label} · ${entry.id}` }));
  const assertionOptions = frozen.neighborhood.assertions.filter((entry) => entry.subject === record.id || (entry.object.kind === "entity" && entry.object.entityId === record.id));
  const selectedEvidence = availableEvidence.filter((entry) => evidenceKeys.includes(JSON.stringify(entry)));
  const boundedText = (value: string, max: number) => value.trim().length > 0 && Array.from(value.trim()).length <= max;
  const aliasValues = aliases.split("\n").map((value) => value.trim()).filter(Boolean);
  const textValid = boundedText(text, entity ? 200 : 128) && (!entity || (aliasValues.length <= 16 && aliasValues.every((value) => boundedText(value, 200))));
  const timeValid = [fromMs, untilMs].every((value) => value === null || (Number.isSafeInteger(value) && value >= 0))
    && (fromMs === null || untilMs === null || fromMs < untilMs);
  const evidenceValid = selectedEvidence.length > 0 && selectedEvidence.length <= 32 && selectedEvidence.some((entry) => entry.stance === "supports");
  const assertionValid = !assertion || (timeValid && evidenceValid && (objectKind === "literal" ? boundedText(objectText, 2048) : frozen.neighborhood.entities.some((entry) => entry.id === objectEntity)));
  const submit = async () => {
    if (pending.current || locked || !confirmed) return;
    let command: MemoryGraphEditCommand;
    const kind = frozen.selection.kind;
    if (kind === "edit") {
      if (!textValid || (!entity && !assertion)) return;
      if ("label" in record) {
        command = { action: "revise_entity", target: targetRecord, label: text.trim(), aliases: aliasValues };
      } else if ("predicate" in record) {
        if (!assertionValid) return;
        command = { action: "revise_assertion", target: targetRecord, predicate: text.trim(),
          object: objectKind === "entity" ? { kind: "entity", entityId: objectEntity } : { kind: "literal", value: objectText.trim() },
          validTime: fromMs === null && untilMs === null ? null : { fromMs, untilMs }, evidence: selectedEvidence };
      }
      else return;
    } else if (kind === "merge") {
      if (!entity || !mergeTarget) return;
      command = { action: "merge", from: targetRecord, into: { id: mergeTarget.id, expectedRevision: mergeTarget.revision } };
    } else if (kind === "split") {
      if (!entity || !textValid || !selectedAssertions.length) return;
      command = { action: "split", from: targetRecord, newId: crypto.randomUUID(), label: text.trim(), evidence: record.evidence,
        assertions: assertionOptions.filter((entry) => selectedAssertions.includes(entry.id)).map((entry) => ({ id: entry.id, expectedRevision: entry.revision })) };
    } else if (kind === "relation") {
      if (!assertion || !otherId || !evidenceValid) return;
      command = { action: "add_relation", kind: relationKind, from: { kind: "assertion", id: record.id },
        to: { kind: "assertion", id: otherId }, evidence: selectedEvidence };
    } else command = { action: "set_status", target: targetRecord, status: kind === "forget" ? "forgotten" : kind === "status" ? status : "active" };
    pending.current = true; setSaving(true); setError(undefined);
    try {
      const receipt = await frozen.api.editMemoryGraph(frozen.revision, command);
      if (mounted.current) onCommitted(receipt);
    } catch (error) {
      if (mounted.current) { setError(String(error)); setLocked(true); }
    } finally { pending.current = false; if (mounted.current) setSaving(false); }
  };
  return <Modal open title={t("memoryGraph.correct")} onCancel={cancel} maskClosable={false} keyboard={!saving} width={560}
    rootClassName="memory-graph-edit" footer={<Space wrap>
      <Button aria-label={t("common.cancel")} disabled={saving} onClick={cancel}>{t("common.cancel")}</Button>
      {locked && <Button disabled={saving} onClick={onReread}>{t("memoryGraph.reread")}</Button>}
      <Button aria-label={t("common.save")} type="primary" danger={selection.kind === "forget" || selection.kind === "merge"} loading={saving}
        disabled={locked || !confirmed || ((selection.kind === "edit" || selection.kind === "split") && !textValid) || ((selection.kind === "merge" || selection.kind === "relation") && !otherId)
          || (selection.kind === "split" && !selectedAssertions.length) || (selection.kind === "edit" && !assertionValid)
          || (selection.kind === "relation" && !evidenceValid)} onClick={() => void submit()}>{t("common.save")}</Button>
    </Space>}>
    <p className="pane-hint">{t("memoryGraph.frozen", { target: frozen.target, revision: frozen.revision })}</p>
    <p><strong>{title}</strong> · {record.id} · v{record.revision}</p>
    {selection.kind === "merge" && mergeTarget && <p role="status">{t("memoryGraph.mergeTarget")}: {mergeTarget.label} · {mergeTarget.id} · v{mergeTarget.revision}</p>}
    {selection.kind === "forget" && <p>{t("memoryGraph.forget")}: {record.id} · v{record.revision}</p>}
    <p>{t("memoryGraph.editConsequences")}</p>
    {(selection.kind === "edit" || selection.kind === "split") && <Input aria-label={t("memoryGraph.editText")} value={text} maxLength={entity ? 200 : 128}
      disabled={saving || locked} onChange={(event) => setText(event.target.value)} />}
    {selection.kind === "edit" && entity && <Input.TextArea aria-label={t("memoryGraph.aliases")} placeholder={t("memoryGraph.aliases")}
      value={aliases} disabled={saving || locked} maxLength={3216} autoSize={{ minRows: 2, maxRows: 5 }} onChange={(event) => setAliases(event.target.value)} />}
    {selection.kind === "edit" && assertion && <Space direction="vertical" style={{ width: "100%" }}>
      <Select aria-label={t("memoryGraph.objectKind")} value={objectKind} disabled={saving || locked} onChange={setObjectKind}
        options={[{ value: "entity", label: t("memoryGraph.objectEntity") }, { value: "literal", label: t("memoryGraph.objectLiteral") }]} />
      {objectKind === "entity" ? <Select aria-label={t("memoryGraph.objectEntity")} value={objectEntity} disabled={saving || locked} onChange={setObjectEntity}
        options={frozen.neighborhood.entities.map((entry) => ({ value: entry.id, label: `${entry.label} · ${entry.id}` }))} style={{ width: "100%" }} />
        : <Input.TextArea aria-label={t("memoryGraph.objectLiteral")} value={objectText} disabled={saving || locked} maxLength={4096}
          autoSize={{ minRows: 2, maxRows: 5 }} onChange={(event) => setObjectText(event.target.value)} />}
      <p>{t("memoryGraph.timeEditor")}</p>
      <InputNumber aria-label={t("memoryGraph.timeFrom")} value={fromMs} min={0} max={Number.MAX_SAFE_INTEGER} precision={0}
        disabled={saving || locked} onChange={(value) => setFromMs(value)} style={{ width: "100%" }} />
      <InputNumber aria-label={t("memoryGraph.timeUntil")} value={untilMs} min={0} max={Number.MAX_SAFE_INTEGER} precision={0}
        disabled={saving || locked} onChange={(value) => setUntilMs(value)} style={{ width: "100%" }} />
      {!timeValid && <Alert type="error" message={t("memoryGraph.invalidTime")} />}
    </Space>}
    {((selection.kind === "edit" && assertion) || selection.kind === "relation") && <Select mode="multiple" aria-label={t("memoryGraph.evidenceEditor")}
      value={evidenceKeys} disabled={saving || locked} onChange={setEvidenceKeys} style={{ width: "100%" }}
      options={availableEvidence.map((entry) => ({ value: JSON.stringify(entry), label: `${entry.sourceId} v${entry.sourceVersion} · ${entry.stance} · ${entry.quote}` }))} />}
    {selection.kind === "status" && <Select aria-label={t("memoryGraph.changeStatus")} value={status} disabled={saving || locked} onChange={setStatus}
      options={[{ value: "active", label: t("memoryGraph.active") }, { value: "inferred", label: t("memoryGraph.inferred") }, { value: "disputed", label: t("memoryGraph.disputed") }]}
      style={{ width: "100%" }} />}
    {selection.kind === "merge" && <Select aria-label={t("memoryGraph.mergeTarget")} value={otherId} options={entityOptions} showSearch optionFilterProp="label"
      style={{ width: "100%" }} disabled={saving || locked} onChange={(id) => { setOtherId(id); setConfirmed(false); }} />}
    {selection.kind === "split" && <Select aria-label={t("memoryGraph.splitAssertions")} mode="multiple" value={selectedAssertions}
      options={assertionOptions.map((entry) => ({ value: entry.id, label: `${entry.predicate} · ${entry.id} · v${entry.revision}` }))}
      style={{ width: "100%" }} disabled={saving || locked} onChange={setSelectedAssertions} />}
    {selection.kind === "relation" && <Space direction="vertical" style={{ width: "100%" }}>
      <Select aria-label={t("memoryGraph.relationKind")} value={relationKind} disabled={saving || locked} onChange={setRelationKind}
        options={[{ value: "contradicts", label: t("memoryGraph.contradicts") }, { value: "supersedes", label: t("memoryGraph.supersedes") }]} />
      <Select aria-label={t("memoryGraph.relationTarget")} value={otherId} disabled={saving || locked} onChange={setOtherId} showSearch optionFilterProp="label"
        options={frozen.neighborhood.assertions.filter((entry) => entry.id !== record.id).map((entry) => ({ value: entry.id, label: `${entry.predicate} · ${entry.id}` }))}
        style={{ width: "100%" }} />
    </Space>}
    <Checkbox checked={confirmed} disabled={saving || locked || (selection.kind === "merge" && !mergeTarget)}
      onChange={(event) => setConfirmed(event.target.checked)}>{t("memoryGraph.confirmEdit")}</Checkbox>
    {error && <Alert type="error" showIcon message={error} description={t("memoryGraph.draftKept")} />}
  </Modal>;
}
