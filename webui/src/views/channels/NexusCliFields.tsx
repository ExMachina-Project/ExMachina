import { Alert, Form, Input, Select } from "antd";
import type { NexusLink, NexusLinkInput } from "../../api";
import { useT } from "../../i18n/core";
import { CLI_MODEL, CLI_PROVIDERS, CODEX_EFFORTS, CODEX_PROFILE, nativeCli, retainCliKey, validCliBaseUrl } from "../../nexus";

export function NexusCliFields({ kind, saved, supported }: { kind: string; saved: NexusLink | null; supported: boolean }) {
  const t = useT();
  const form = Form.useFormInstance<NexusLinkInput>();
  const id = Form.useWatch("id", form);
  const command = Form.useWatch("command", form) || "";
  const provider = Form.useWatch("cliProvider", form);
  const base = Form.useWatch("cliBaseUrl", form);
  const legacy = saved?.kind === kind && !nativeCli(kind, saved.command) && command.trim() === saved.command?.trim();
  const keepKey = retainCliKey(saved, { id, kind, command, cliProvider: provider, cliBaseUrl: base });
  const protocols = CLI_PROVIDERS[kind];
  const defaultOption = { value: "", label: t("nexus.cliDefault") };
  const trim = (value?: string) => value?.trim() ?? "";
  return <>
    <Alert type={legacy ? "warning" : "info"} showIcon className="nexus-cli-hint"
      title={t(!supported ? "nexus.cliUnsupported" : legacy ? "nexus.cliLegacy" : "nexus.cliHint", { cmd: kind })} />
    <Form.Item name="command" label={t("nexus.f.commandOverride")} extra={t("nexus.f.commandOverrideExtra", { cmd: kind })}
      rules={[{ validator: async (_, value) => {
        if (supported && !nativeCli(kind, value) && !(saved?.kind === kind && trim(saved.command) === trim(value))) {
          throw new Error(t("nexus.f.commandInvalid", { cmd: kind }));
        }
      } }]}>
      <Input placeholder={kind} allowClear />
    </Form.Item>
    {supported && !legacy && <>
      <Form.Item name="cliProvider" label={t("nexus.f.cliProvider")} extra={!provider && saved?.kind === kind && saved.cliProvider ? t("nexus.cliReset") : undefined}
        rules={[{ validator: async (_, value) => { if (value && !protocols.includes(value)) throw new Error(t("nexus.f.providerInvalid")); } }]}>
        <Select aria-label={t("nexus.f.cliProvider")} placeholder={defaultOption.label}
          options={[defaultOption, ...protocols.map((value) => ({ value, label: t("nexus.provider." + value) }))]} />
      </Form.Item>
      <Form.Item name="cliModel" label={t("nexus.f.cliModel")} rules={[
        { required: !!provider, whitespace: true, message: t("nexus.f.modelRequired") },
        { pattern: CLI_MODEL, transform: trim, message: t("nexus.f.modelInvalid") },
      ]}>
        <Input placeholder={provider ? t("nexus.f.modelRequired") : defaultOption.label} maxLength={256} allowClear />
      </Form.Item>
      {provider && <>
        <Form.Item name="cliBaseUrl" label={t("nexus.f.cliBaseUrl")} extra={t("nexus.f.baseHelp")} required
          rules={[{ validator: async (_, value) => { if (!validCliBaseUrl(value || "")) throw new Error(t("nexus.f.baseInvalid")); } }]}>
          <Input autoComplete="off" placeholder="https://api.example.com/v1" />
        </Form.Item>
        <Form.Item name="apiKey" label={t("nexus.f.cliKey")} extra={t(keepKey ? "nexus.f.keepKey" : "nexus.f.newKey")}
          rules={[{ required: !keepKey, whitespace: true, message: t("nexus.f.keyRequired") },
            { pattern: /^[!-~]{1,8192}$/, transform: trim, message: t("nexus.f.keyInvalid") }]}>
          <Input.Password autoComplete="new-password" placeholder={keepKey ? t("nexus.f.keyConfigured") : undefined} />
        </Form.Item>
      </>}
      {kind === "codex" && <>
        {!provider && <Form.Item name="cliProfile" label={t("nexus.f.cliProfile")} extra={t("nexus.f.profileHelp")}
          rules={[{ pattern: CODEX_PROFILE, transform: trim, message: t("nexus.f.profileInvalid") }]}>
          <Input placeholder={defaultOption.label} maxLength={64} allowClear />
        </Form.Item>}
        <Form.Item name="cliEffort" label={t("nexus.f.cliEffort")}>
          <Select aria-label={t("nexus.f.cliEffort")} placeholder={defaultOption.label}
            options={[defaultOption, ...CODEX_EFFORTS.map((value) => ({ value, label: t("nexus.effort." + value) }))]} />
        </Form.Item>
      </>}
    </>}
  </>;
}
