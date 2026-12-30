import React, { useCallback, useEffect, useRef, useState } from "react";
import { Alert, Input, Modal, Select } from "antd";
import { api } from "../../api";
import { connectionKey as refKey, ConnectionManagementError, type ConnectionDirectoryRecord, type ConnectionReference, type ConnectionRelationValue } from "../../api/nexus";
import { useT } from "../../i18n/core";
import { confirmDiscard, useUnsavedChanges } from "../../settingsNavigation";
import { createConnectionReadGuard } from "./connectionScope";
import type { OperationRequestTicket } from "../../operationRequestScope";

export interface ConnectionManagementState { dirty: boolean; busy: boolean }
export interface ConnectionRelationDraft {
  record: ConnectionDirectoryRecord;
  relation?: ConnectionRelationValue;
  remove?: boolean;
}
type Candidate = { reference: ConnectionReference; displayName: string; account?: string };

function newRelationId(): string {
  // getRandomValues also works on supported non-secure LAN origins; no Math.random fallback.
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 15) | 64;
  bytes[8] = (bytes[8] & 63) | 128;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

/** The record and old relation are frozen for this mounted draft, never taken from filters/defaults. */
export function ConnectionRelationDialog({ draft, current, retired, onClose, onStateChange }: {
  draft: ConnectionRelationDraft;
  current: () => boolean;
  retired: boolean;
  onClose: (saved: boolean, recheck?: boolean) => void;
  onStateChange: (state: ConnectionManagementState) => void;
}): React.ReactElement {
  const t = useT();
  const { record, relation, remove = false } = draft;
  const anchor = record.reference!;
  const anchorIsAi = anchor.kind === "external_agent";
  const original = relation ? (anchorIsAi ? relation.to : relation.from) : undefined;
  const [candidateKind, setCandidateKind] = useState<"software" | "device" | "external_agent">(original?.kind ?? (anchorIsAi ? "software" : "external_agent"));
  const [kind, setKind] = useState<ConnectionRelationValue["kind"]>(relation?.kind ?? "embedded_in");
  const [selected, setSelected] = useState<ConnectionReference | undefined>(original);
  const [selectionTicket, setSelectionTicket] = useState<OperationRequestTicket | null>(null);
  const [candidates, setCandidates] = useState<Candidate[]>([]);
  const [search, setSearch] = useState("");
  const [loading, setLoading] = useState(!remove);
  const [limited, setLimited] = useState(false);
  const [readError, setReadError] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [requiresRecheck, setRequiresRecheck] = useState(false);
  const pending = useRef(false);
  const [guard] = useState(createConnectionReadGuard);
  const [received, setReceived] = useState<OperationRequestTicket | null>(null);
  const mounted = useRef(true);
  const controller = useRef<AbortController | null>(null);
  const controllerHasRead = useRef(false);
  const requestId = useRef<string | null>(null);
  const dirty = remove || kind !== (relation?.kind ?? "embedded_in")
    || (anchorIsAi && candidateKind !== (original?.kind ?? "software"))
    || (selected ? !original || refKey(selected) !== refKey(original) : Boolean(original));
  const locked = busy || requiresRecheck || retired;
  const selectedVisible = !!selected && candidates.some(({ reference }) => refKey(reference) === refKey(selected));
  const needsSelection = !!selected && received !== selectionTicket;
  const canSave = dirty && !locked && (remove || (!loading && !readError && !!received && selectedVisible && !needsSelection));
  useUnsavedChanges(dirty || busy, busy);

  useEffect(() => { onStateChange({ dirty, busy }); }, [dirty, busy, onStateChange]);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; guard.invalidate(); controller.current?.abort(); onStateChange({ dirty: false, busy: false }); };
  }, [guard, onStateChange]);

  const loadCandidates = useCallback(async (query: string) => {
    if (remove || pending.current || !current()) return;
    controller.current?.abort();
    const abort = new AbortController();
    controller.current = abort;
    const request = guard.begin();
    const active = () => !abort.signal.aborted && guard.isCurrent(request) && current();
    setLoading(true); setReadError(false);
    try {
      // 候选与主目录一样，在当前挂载清理结束后再用仍有效的票据发请求。
      await Promise.resolve();
      if (!active()) return;
      const page = await api.connectionDirectory({ kind: candidateKind, search: query || undefined, limit: 50, offset: 0 }, abort.signal);
      if (!active()) return;
      if (!page.managementCapabilities?.relations || page.records.some((item) => item.sourceRef.scope.instanceId !== anchor.instanceId)) {
        throw new ConnectionManagementError("invalid_response");
      }
      const next = page.records.flatMap((candidate): Candidate[] => candidate.reference
        && candidate.reference.kind === candidateKind && candidate.reference.instanceId === anchor.instanceId
        && candidate.reference.connectionId !== anchor.connectionId && candidate.readiness.freshness !== "stale"
        && !candidate.sourceRef.scope.projectId && candidate.registrationState && candidate.registrationState !== "deleted"
        ? [{ reference: candidate.reference, displayName: candidate.displayName, account: candidate.sourceRef.scope.accountId }] : []);
      setCandidates(next); setLimited(page.truncated); setReceived(request);
      // 仅首次加载可核对编辑时的原端点；后续搜索即使命中同一代际，也须由用户再次选定。
      if (original && !query && !controllerHasRead.current && next.some(({ reference }) => refKey(reference) === refKey(original))) {
        setSelectionTicket(request);
      }
    } catch {
      if (active()) setReadError(true);
    } finally {
      if (active()) { controllerHasRead.current = true; setLoading(false); }
    }
  }, [remove, candidateKind, anchor.instanceId, anchor.connectionId, current, guard, original]);

  useEffect(() => {
    if (!retired) void loadCandidates("");
    return () => { guard.invalidate(); controller.current?.abort(); };
  }, [guard, loadCandidates, retired]);

  const submit = async () => {
    if (!canSave || requestId.current || pending.current || !current() || (!remove && (!received || !guard.isCurrent(received)))) return;
    pending.current = true; setBusy(true); setError(null);
    try {
      requestId.current = relation?.id ?? newRelationId();
      const value: ConnectionRelationValue = remove ? relation! : {
        id: requestId.current, kind, revision: (relation?.revision ?? 0) + 1,
        from: anchorIsAi ? anchor : selected!, to: anchorIsAi ? selected! : anchor,
      };
      await api.mutateConnectionRelation({ connection: anchor, action: remove ? "remove" : "upsert",
        relation: value, expectedRevision: relation?.revision ?? 0 });
      if (!mounted.current) return;
      if (current()) onClose(true);
      else { setError(t("nexus.catalogReceiptAfterSwitch")); setRequiresRecheck(true); }
    } catch (failure) {
      if (!mounted.current) return;
      const code = failure instanceof ConnectionManagementError ? failure.code : "unconfirmed";
      setError(t(`nexus.catalogRelationError.${code}`));
      // A failed/invalid response may follow a committed mutation. Never auto-rebase or replay.
      setRequiresRecheck(true);
    } finally {
      pending.current = false;
      if (mounted.current) setBusy(false);
    }
  };

  const options = [...candidates];
  if (selected && !options.some((candidate) => refKey(candidate.reference) === refKey(selected))) {
    options.unshift({ reference: selected, displayName: selected.connectionId });
  }
  const actionLabel = t(remove ? "nexus.catalogRemoveRelation" : "common.save");
  return <Modal
    open
    title={t(remove ? "nexus.catalogRemoveRelation" : relation ? "nexus.catalogEditRelation" : "nexus.catalogAddRelation")}
    onCancel={() => { if (!pending.current) confirmDiscard(dirty, () => onClose(false, requiresRecheck)); }}
    onOk={() => void submit()}
    okText={actionLabel}
    okButtonProps={{ "aria-label": actionLabel, "aria-busy": busy, danger: remove, disabled: !canSave }}
    confirmLoading={busy}
    closable={!busy}
    maskClosable={!busy}
    keyboard={!busy}
    width={560}
  >
    <div className="connection-relation-form">
      <Alert type="info" showIcon title={t("nexus.catalogRelationBoundary")} />
      <strong>{t("nexus.catalogFrozenTarget", { name: record.displayName })}</strong>
      <code>{JSON.stringify(anchor)}</code>
      {retired && <Alert type="warning" title={t("nexus.catalogDraftRetired")} />}
      {error && <Alert type="error" showIcon title={error} description={t("nexus.catalogRelationRecheck")} />}
      {remove ? <>
        <p>{t("nexus.catalogRelationRemoveBoundary")}</p>
        <code>{JSON.stringify(relation)}</code>
      </> : <>
        <label htmlFor="connection-relation-kind">{t("nexus.catalogRelationType")}</label>
        <Select id="connection-relation-kind" value={kind} disabled={locked}
          onChange={setKind} options={(["embedded_in", "provided_by"] as const).map((value) => ({ value, label: t(`nexus.catalogRelationKind.${value}`) }))} />
        {anchorIsAi && <>
          <label htmlFor="connection-relation-target-kind">{t("nexus.catalogType")}</label>
          <Select<ConnectionReference["kind"]> id="connection-relation-target-kind" value={candidateKind} disabled={locked}
            onChange={(value) => {
              if (value !== "software" && value !== "device") return;
              guard.invalidate(); controller.current?.abort(); setReceived(null);
              setSelected(undefined); setCandidates([]); setLoading(true); setReadError(false); setLimited(false);
              setSearch(""); setCandidateKind(value);
            }}
            options={["software", "device"].map((value) => ({ value, label: t(`nexus.catalogKind.${value}`) }))} />
        </>}
        <Input.Search aria-label={t("nexus.catalogRelationSearch")} placeholder={t("nexus.catalogRelationSearch")} value={search}
          disabled={locked} onChange={(event) => setSearch(event.target.value)} onSearch={(query) => void loadCandidates(query)} />
        {readError && <Alert type="warning" showIcon title={t("nexus.catalogRelationCandidatesFailed")} />}
        {!retired && !loading && !readError && selected && (!selectedVisible || needsSelection) &&
          <Alert type="warning" title={t(selectedVisible ? "nexus.catalogReselectCandidate" : "nexus.catalogCandidateMissing")} />}
        {limited && <p className="dim">{t("nexus.catalogRelationCandidatesLimited")}</p>}
        <label htmlFor="connection-relation-target">{t("nexus.catalogRelationTarget")}</label>
        <Select id="connection-relation-target" value={selected && !needsSelection ? refKey(selected) : undefined}
          disabled={locked || loading || readError} loading={loading && !retired}
          onChange={(value) => {
            if (locked || !current() || !received || !guard.isCurrent(received)) return;
            setSelected(candidates.find((option) => refKey(option.reference) === value)?.reference);
            setSelectionTicket(received);
          }}
          options={options.map((option) => ({ value: refKey(option.reference), disabled: !option.account, label: `${option.displayName} · ${option.account ?? "—"} · ${option.reference.connectionId} · ${option.reference.generation}` }))} />
        {selected && <code>{JSON.stringify(selected)}</code>}
      </>}
    </div>
  </Modal>;
}
