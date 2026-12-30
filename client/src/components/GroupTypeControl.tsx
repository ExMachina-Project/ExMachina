import { useEffect, useRef, useState } from "react";
import { Alert, Button, Modal, Select, Tag } from "antd";
import type { ExmClient } from "../api/client";
import type { GroupMeta } from "../api/core";
import { isPeerGroup } from "../api/groups";
import type { Translate } from "../translate";

/** 只转换显式组定义，不改旧会话。未知回执必须显式重读，不能再次点击重发。 */
export function GroupTypeControl({ api, group, disabled = false, onConverted, onBusyChange, t }: {
  api: Pick<ExmClient["api"], "groups" | "groupAgents" | "convertGroupType">; group: GroupMeta; disabled?: boolean;
  onConverted: (group: GroupMeta) => void | Promise<void>; onBusyChange?: (busy: boolean) => void; t: Translate;
}) {
  const [snapshot, setSnapshot] = useState(group);
  const [members, setMembers] = useState<{ value: string; label: string }[]>([]);
  const [primary, setPrimary] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [needsRead, setNeedsRead] = useState(false);
  const [error, setError] = useState("");
  const alive = useRef(false); const pending = useRef(false); const generation = useRef(0);
  const latest = useRef({ id: group.id, disabled }); latest.current = { id: group.id, disabled };
  const callbacks = useRef({ onConverted, onBusyChange }); callbacks.current = { onConverted, onBusyChange };
  useEffect(() => { alive.current = true; return () => { alive.current = false; generation.current += 1; }; }, []);
  useEffect(() => {
    const seq = ++generation.current;
    setSnapshot(group); setMembers([]); setPrimary(undefined); setNeedsRead(false); setError("");
    void api.groupAgents(group.id).then((items) => {
      if (alive.current && seq === generation.current) setMembers(items.map((item) => ({ value: item.identifier, label: `${item.name} · ${item.identifier}` })));
    }).catch((failure: unknown) => { if (alive.current && seq === generation.current) setError(String(failure)); });
    return () => { generation.current += 1; };
  }, [api, group.id, group.groupType]);
  const setPending = (value: boolean) => { pending.current = value; setBusy(value); callbacks.current.onBusyChange?.(value); };
  const kind = snapshot.groupType ?? "hierarchical";
  const valid = kind === "hierarchical" || isPeerGroup(snapshot);
  const canConvert = valid && !disabled && !busy && !needsRead && !snapshot.builtin && (kind !== "peer" || members.some((member) => member.value === primary));
  const read = async () => {
    if (pending.current || latest.current.disabled) return;
    const seq = ++generation.current; const id = snapshot.id;
    setPending(true);
    try {
      const [list, agents] = await Promise.all([api.groups(), api.groupAgents(id)]);
      if (!alive.current || seq !== generation.current || latest.current.id !== id) return;
      const next = list.groups.filter((item) => item.id === id);
      if (next.length !== 1 || ((next[0].groupType ?? "hierarchical") !== "hierarchical" && !isPeerGroup(next[0]))) throw new Error(t("peer.convertFailed"));
      setSnapshot(next[0]); setMembers(agents.map((item) => ({ value: item.identifier, label: `${item.name} · ${item.identifier}` })));
      setPrimary(undefined); setNeedsRead(false); setError("");
      await callbacks.current.onConverted(next[0]);
    } catch (failure) { if (alive.current && seq === generation.current) { setNeedsRead(true); setError(String(failure)); } }
    finally { if (alive.current) setPending(false); }
  };
  const confirm = () => {
    if (!canConvert || pending.current) return;
    const original = snapshot; const expectedType = kind; const chosenPrimary = primary; const seq = generation.current;
    Modal.confirm({ title: t("peer.convert"), content: <div style={{ overflowWrap: "anywhere" }}>
      <p>{original.name} · {original.id}</p>
      <p>{t(`peer.${kind}`)} → {t(kind === "peer" ? "peer.hierarchical" : "peer.peer")}</p>
      {kind === "peer" && <p>{t("peer.primary")} · {chosenPrimary}</p>}
      <p>{t("peer.convertHint")}</p>
    </div>, onOk: async () => {
      if (!alive.current || pending.current || latest.current.disabled || latest.current.id !== original.id || generation.current !== seq) return;
      setPending(true); setError("");
      try {
        const next = await api.convertGroupType(original.id, { expectedType, groupType: expectedType === "peer" ? "hierarchical" : "peer",
          ...(expectedType === "peer" ? { primary: chosenPrimary } : {}) });
        if (!alive.current || seq !== generation.current || latest.current.id !== original.id) return;
        setSnapshot(next); setPrimary(undefined);
        await callbacks.current.onConverted(next);
      } catch (failure) { if (alive.current && seq === generation.current) { setNeedsRead(true); setError(`${String(failure)} · ${t("peer.convertFailed")}`); } }
      finally { if (alive.current) setPending(false); }
    } });
  };
  return <div style={{ minWidth: 0, overflowWrap: "anywhere" }} data-testid="group-type-control">
    {valid ? <Tag>{t(kind === "peer" ? "peer.peer" : "peer.hierarchical")}</Tag> : <Alert type="error" title={t("peer.convertFailed")} />}
    <p>{t("peer.convertHint")}</p>
    {error && <Alert type="warning" title={error} />}
    {valid && kind === "peer" && <Select aria-label={t("peer.primary")} placeholder={t("peer.primary")} value={primary} options={members}
      style={{ width: "100%", marginBlock: 8 }} disabled={disabled || busy || needsRead} onChange={setPrimary} />}
    <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
      <Button disabled={!canConvert} onClick={confirm}>{t("peer.convert")}</Button>
      <Button disabled={disabled || busy} onClick={() => void read()}>{t("peer.refresh")}</Button>
    </div>
  </div>;
}
