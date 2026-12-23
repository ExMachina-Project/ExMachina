import React from "react";
import { Tag } from "antd";
import type { DeviceGrant, PhysicalDeviceNode } from "../../api/devices";
import { useT } from "../../i18n/core";

export interface DeviceScope { workspace: string; session: string; revision: number }

export function GrantFacts({ grants }: { grants: DeviceGrant[] }): React.ReactElement {
  const t = useT();
  const valid = (grant: DeviceGrant) => !!grant.agentId && !grant.revokedAt && !!grant.capabilities.length;
  return <div className="device-grants">
    {t("devices.authorizations", { count: grants.filter(valid).length })}
    {grants.map((grant) => <div key={grant.id}>
      <Tag color={valid(grant) ? "success" : "default"}>{t(grant.revokedAt ? "devices.revoked" : valid(grant) ? "devices.granted" : "devices.inactive")}</Tag>
      {grant.agentId ?? "—"} · {grant.sessionId ?? t("devices.anySession")} · {grant.capabilities.join(", ") || "—"}
    </div>)}
  </div>;
}

/** 纯展示分区，不复用远程节点的选中状态、绑定边、编辑或删除回调。 */
export function DeviceTopology({ scope, nodes }: { scope: DeviceScope; nodes: PhysicalDeviceNode[] | null | undefined }): React.ReactElement {
  const t = useT();
  return <section className="device-topology" data-testid="device-topology">
    <h4>{t("devices.topology")}</h4>
    <p>{t("devices.binding", { session: scope.session, workspace: scope.workspace })}</p>
    {nodes === undefined ? t("devices.legacyTopology") : nodes === null ? t("devices.noTopology") : nodes.length === 0 ? t("devices.noNodes") : nodes.map((node) =>
      <details key={node.deviceId} data-physical-device={node.deviceId}>
        <summary>{node.name} · {node.deviceId} · {node.status}</summary>
        <div>{node.deviceKind} · {t(node.enabled ? "nexus.enabled" : "nexus.disabled")} · {node.capabilities.join(", ")}</div>
        <GrantFacts grants={node.grants} />
      </details>)}
  </section>;
}
