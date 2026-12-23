import { Button, Select } from "antd";
import type { AgentDefinition } from "../types";
import type { PeerStartOptions } from "../api/peer";
import type { Translate } from "../translate";

/** 用户选择只用于下一根，运行期间冻结；重复档案仍是不同槽位。 */
export function PeerStartSelector({ agents, value, onChange, disabled, t }: {
  agents: AgentDefinition[]; value?: PeerStartOptions; onChange: (value: PeerStartOptions) => void; disabled: boolean; t: Translate;
}) {
  const defaults = agents.map((agent) => agent.identifier).sort();
  const instances = value?.instances.length ? value.instances : defaults.length <= 8 ? defaults : [];
  const update = (next: string[], removed?: number) => {
    let reporterIndex = value?.reporterIndex;
    if (removed != null && reporterIndex != null) {
      if (removed === reporterIndex) reporterIndex = undefined;
      else if (removed < reporterIndex) reporterIndex -= 1;
    }
    onChange({ instances: next, reporterIndex });
  };
  return <details data-testid="peer-roster" style={{ minWidth: 0, flex: "none", overflowWrap: "anywhere" }}>
    <summary style={{ cursor: "pointer", padding: "6px 10px" }}>{t("peer.nextRoster")} · {instances.length}
      {instances.length < 2 && <span role="alert"> · {t("peer.rosterRequired")}</span>}
    </summary>
    <fieldset aria-label={t("peer.nextRoster")} disabled={disabled} style={{ minWidth: 0, margin: 0, padding: 10, border: 0, maxHeight: "35dvh", overflowY: "auto" }}>
      <p>{t("peer.rosterHint")}</p>
      {instances.map((identifier, index) => <div key={index} style={{ display: "flex", flexWrap: "wrap", gap: 8, marginBottom: 8 }}>
        <Select aria-label={t("peer.slot", { n: index + 1 })} value={identifier} disabled={disabled} style={{ flex: "1 1 180px", minWidth: 0 }}
          options={agents.map((agent) => ({ value: agent.identifier, label: `${agent.name} · ${agent.identifier}` }))}
          onChange={(id) => update(instances.map((item, position) => position === index ? id : item))} />
        <Button disabled={disabled || instances.length <= 2} onClick={() => update(instances.filter((_, position) => position !== index), index)}>{t("peer.removeSlot")}</Button>
      </div>)}
      <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
        <Button disabled={disabled || instances.length >= 8 || !agents.length} onClick={() => update([...instances, agents[0].identifier])}>{t("peer.addSlot")}</Button>
        <Select aria-label={t("peer.reporter")} disabled={disabled || !instances.length} value={value?.reporterIndex ?? -1} style={{ flex: "1 1 180px", minWidth: 0 }}
          options={[{ value: -1, label: t("peer.reporterDefault") }, ...instances.map((id, index) => ({ value: index, label: `${index + 1} · ${agents.find((agent) => agent.identifier === id)?.name ?? id}` }))]}
          onChange={(index) => onChange({ instances, reporterIndex: index < 0 ? undefined : index })} />
      </div>
    </fieldset>
  </details>;
}
