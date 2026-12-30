import { Button, Form, Select } from "antd";
import { api, type NexusLinkMode } from "../api";
import { useReadResource } from "../hooks/useReadResource";
import { useT } from "../i18n/core";
import { canUseCli, type NexusBinding } from "../nexus";

/** Shared by creation forms and the settings dialog. Omit linkMode on legacy gateways. */
export function NexusBindingEditor({ value, onChange, peer = false, target }: {
  value?: NexusBinding; onChange?: (next: NexusBinding) => void; peer?: boolean;
  target: "createSingle" | "editSingle" | "createMember" | "editMember";
}) {
  const t = useT();
  const { data, error, loading, refresh } = useReadResource("nexus-bindings", api.nexusLinks);
  // Legacy /singles omits bindings and legacy /agents ignores them on creation.
  if (data && !data.cliAgentBackend && (target === "editSingle" || target === "createMember")) return null;
  const id = value?.link || "";
  const mode = value?.linkMode ?? "delegate";
  const selected = data?.links.find((link) => link.id === id);
  const cli = !peer && canUseCli(data, id);
  const needsAttention = !!data && !!id && !selected?.enabled;
  const note = !data ? undefined : needsAttention ? "nexus.linkUnavailable" : !data.cliAgentBackend ? "nexus.cliUnsupported"
    : peer ? "nexus.peerDelegate" : id && !cli ? "nexus.delegateOnly" : !id ? "agents.f.linkExtra" : undefined;
  return <>
    <Form.Item label={t("agents.f.link")} extra={error ? <>
      {t("nexus.linksFailed")} <Button type="link" size="small" onClick={() => void refresh()}>{t("common.retry")}</Button>
    </> : note && t(note)}>
      <Select allowClear aria-label={t("agents.f.link")} placeholder={t("agents.f.linkPh")} value={id || undefined}
        loading={loading} disabled={!data || undefined} notFoundContent={t("agents.f.linkEmpty")}
        options={data?.links.map((link) => ({ value: link.id, label: link.name + " (" + link.id + ")", disabled: !link.enabled }))}
        onChange={(link?: string) => onChange?.({ link: link || "", ...(data?.cliAgentBackend && {
          linkMode: link && !peer && canUseCli(data, link) ? mode : "delegate",
        }) })} />
    </Form.Item>
    {id && data?.cliAgentBackend && (cli || mode !== "delegate") && <Form.Item label={t("nexus.mode")}
      extra={<>{t("nexus.modeHint." + mode)} {mode !== "delegate" && t("nexus.cliScope")}
        {mode === "subagent" && target === "createSingle" && t("nexus.spawnOnCreate")}
        {mode === "subagent" && target === "createMember" && t("nexus.spawnOnMember")}</>}>
      <Select aria-label={t("nexus.mode")} value={mode} onChange={(linkMode: NexusLinkMode) => onChange?.({ link: id, linkMode })}
        options={["delegate", "subagent", "backend"].map((key) => ({ value: key, label: t("nexus.mode." + key), disabled: key !== "delegate" && !cli }))} />
    </Form.Item>}
  </>;
}
