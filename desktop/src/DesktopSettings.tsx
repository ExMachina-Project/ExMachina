import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, App, Button, Form, Input, Modal, Select, Switch, Tabs } from "antd";
import { desktopInvoke, type DesktopConfig } from "./native";
import { CopyOutlined, ReloadOutlined } from "@ant-design/icons";
import type { ExmClient } from "../../client/src/api/client";
import type { LlmProfile } from "../../client/src/api/core";
import { ModelCompactionEditor, ModelCompactionHelp, policySummary, useModelPolicies } from "../../client/src/components/ModelCompactionEditor";
import { policyUpdate } from "../../client/src/modelCompactionDraft";
import { desktopTranslate as t } from "./projects";

function NativeSettings({ onRestartGateway }: { onRestartGateway?: (config: DesktopConfig) => Promise<void> }) {
  const { message } = App.useApp();
  const [form] = Form.useForm<DesktopConfig>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    if (window.__TAURI__) void desktopInvoke<DesktopConfig>("get_desktop_config").then((cfg) => form.setFieldsValue(cfg)).catch((e: unknown) => setError(String(e)));
  }, [form]);
  if (!window.__TAURI__) return <Alert type="info" title="窗口行为、系统通知和快捷键在原生桌面客户端中设置。" />;
  return <Form form={form} layout="vertical" onFinish={async (values) => {
    setBusy(true); setError("");
    try { await desktopInvoke("set_desktop_config", { ...values }); message.success("桌面设置已保存"); }
    catch (e) { setError(String(e)); } finally { setBusy(false); }
  }}>
      {error && <Alert type="error" title={error} />}
      <Form.Item name="allowLan" label="允许局域网手机连接" extra="重启本机实例后生效。仅在可信局域网或 VPN 内使用；连接仍需要实例访问密钥。" valuePropName="checked"><Switch /></Form.Item>
    <Form.Item name="exitOnClose" label="关闭窗口时退出应用" extra="关闭此选项后，窗口关闭时会驻留托盘。" valuePropName="checked"><Switch /></Form.Item>
    <Form.Item name="shortcut" label="唤起 / 隐藏快捷键" rules={[{ required: true }]}><Input /></Form.Item>
    <Form.Item name="notifyApproval" label="审批通知" valuePropName="checked"><Switch /></Form.Item>
    <Form.Item name="notifyCron" label="自动化通知" valuePropName="checked"><Switch /></Form.Item>
    <Form.Item name="notifyTaskDone" label="任务完成通知" valuePropName="checked"><Switch /></Form.Item>
    <Button htmlType="submit" loading={busy} type="primary">保存桌面设置</Button>
    {onRestartGateway && <Button style={{ marginLeft: 8 }} icon={<ReloadOutlined />} disabled={busy} onClick={async () => {
      setBusy(true); setError("");
      try {
        await form.validateFields();
        const config = form.getFieldsValue(true);
        await onRestartGateway(config);
        message.success("本机实例已重启");
      }
      catch (e) { setError(String(e)); }
      finally { setBusy(false); }
    }}>应用网络设置并重启</Button>}
  </Form>;
}
export function DesktopSettings({ open, onClose, consoleUrl, mobileUrl, accessKey, onRestartGateway, client }: {
  open: boolean; onClose: () => void; consoleUrl?: string; mobileUrl?: string; accessKey?: string; onRestartGateway?: (config: DesktopConfig) => Promise<void>; client?: ExmClient;
}) {
  const { message } = App.useApp();
  const [profiles, setProfiles] = useState<LlmProfile[]>([]);
  const [selected, setSelected] = useState("");
  const [providerName, setProviderName] = useState("");
  const [baseUrl, setBaseUrl] = useState("");
  const [model, setModel] = useState("");
  const [apiKey, setApiKey] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [readFailed, setReadFailed] = useState(false);
  const [loading, setLoading] = useState(false);
  const [policyError, setPolicyError] = useState("");
  const [modelIndex, setModelIndex] = useState(0);
  const sequence = useRef(0);
  const pending = useRef(false);
  const profile = profiles.find(p => p.id === selected) ?? null;
  const policies = useModelPolicies(client?.api, profile, open && !!profile);
  const resetDrafts = policies.reset;
  const invalidateRequests = useCallback(() => { ++sequence.current; }, []);
  const dirty = policies.drafts.size > 0;
  const catalog = policies.catalog(profile?.models ?? []);
  const entry = profile?.models[modelIndex];
  const resetPolicies = () => { policies.reset(); setModelIndex(0); setPolicyError(""); };
  const chooseProfile = (next?: LlmProfile) => {
    setSelected(next?.id ?? ""); setProviderName(next?.name ?? ""); setBaseUrl(next?.baseUrl ?? "");
    setModel(next?.model ?? ""); setApiKey(""); resetPolicies();
  };
  const safeToLeave = () => !pending.current && !busy && (!dirty || window.confirm(t("compact.discard")));
  useEffect(() => {
    if (!open || (!dirty && !busy)) return;
    const unload = (event: BeforeUnloadEvent) => { event.preventDefault(); event.returnValue = ""; };
    window.addEventListener("beforeunload", unload);
    return () => window.removeEventListener("beforeunload", unload);
  }, [open, dirty, busy]);
  const refreshProfiles = useCallback(async () => {
    if (!client) return;
    const request = ++sequence.current;
    setLoading(true);
    try {
      const result = await client.api.llmProfiles();
      if (request !== sequence.current) return;
      setReadFailed(false); setError("");
      setProfiles(result.profiles);
      const active = result.profiles.find(item => item.id === result.active);
      setSelected(active?.id ?? ""); setProviderName(active?.name ?? ""); setBaseUrl(active?.baseUrl ?? ""); setModel(active?.model ?? "");
    } catch (e) { if (request === sequence.current) { setReadFailed(true); setError(String(e)); } }
    finally { if (request === sequence.current) setLoading(false); }
  }, [client]);
  useLayoutEffect(() => {
    setProfiles([]); setSelected(""); setProviderName(""); setBaseUrl(""); setModel(""); setApiKey("");
    setBusy(false); setReadFailed(false); setError(""); setPolicyError(""); setModelIndex(0); pending.current = false;
    resetDrafts();
    if (open) void refreshProfiles();
    return invalidateRequests;
  }, [open, refreshProfiles, resetDrafts, invalidateRequests]);
  const savePolicy = async () => {
    if (!client || !profile || !policies.writable || !dirty || busy || pending.current || loading || readFailed || policyError) return;
    if (catalog.issues.size) { setModelIndex(catalog.issues.values().next().value!.index); return; }
    const request = sequence.current;
    pending.current = true; setBusy(true);
    try {
      const supported = await client.api.supportsModelCompaction();
      if (request !== sequence.current) return;
      if (!supported) { setPolicyError(t("compact.unsupported")); return; }
      const result = await client.api.saveLlmProfile(policyUpdate(profile, catalog.models));
      if (request !== sequence.current) return;
      if (result.ok !== true || result.id !== profile.id || !result.revision?.trim()) { setPolicyError(t("compact.unknown")); return; }
      const models = profile.models.map((row, i) => {
        const next = catalog.models[i].compactionTrigger;
        return next ? { ...row, compactionTrigger: next.mode === "inherit" ? undefined : next } : row;
      });
      setProfiles(list => list.map(p => p === profile ? { ...profile, revision: result.revision, models } : p));
      policies.reset(); message.success(t("compact.saved"));
    } catch { if (request === sequence.current) setPolicyError(t("compact.saveError")); }
    finally { if (request === sequence.current) { pending.current = false; setBusy(false); } }
  };
  const saveProfile = async () => {
    if (!client || busy || dirty || loading || readFailed || !providerName.trim() || !baseUrl.trim() || !model.trim()) return;
    const request = sequence.current;
    setBusy(true); setError("");
    try {
      const result = await client.api.saveLlmProfile({
        ...(selected ? { id: selected, expectedRevision: profile?.revision } : {}), name: providerName.trim(), baseUrl: baseUrl.trim(), model: model.trim(),
        ...(apiKey.trim() ? { apiKey: apiKey.trim() } : {}),
      });
      if (request !== sequence.current) return;
      await client.api.activateLlmProfile(result.id);
      if (request !== sequence.current) return;
      setApiKey(""); setModelIndex(0); setBusy(false); message.success("模型连接已保存并设为当前默认"); await refreshProfiles();
    } catch (e) { if (request === sequence.current) setError(String(e)); }
    finally { if (request === sequence.current) setBusy(false); }
  };
  const testProfile = async () => {
    if (!client || !selected || busy) return;
    const request = sequence.current;
    setBusy(true); setError("");
    try {
      const result = await client.api.testLlmProfile(selected);
      if (request !== sequence.current) return;
      if (!result.ok) throw new Error(result.error ?? result.message ?? "连接测试失败");
      message.success(`连接成功${result.latencyMs ? ` · ${result.latencyMs} ms` : ""}`);
    } catch (e) { if (request === sequence.current) setError(String(e)); }
    finally { if (request === sequence.current) setBusy(false); }
  };
  return <Modal open={open} onCancel={() => { if (safeToLeave()) onClose(); }} footer={null} title="桌面设置" width={640} className="desk-settings" destroyOnHidden>
    <Tabs items={[
      { key: "native", label: "桌面", children: <NativeSettings onRestartGateway={onRestartGateway} /> },
      { key: "mobile", label: "手机连接", children: mobileUrl && accessKey ? <div className="desk-mobile-connect">
        <Alert type="warning" title="仅在可信局域网或 VPN 使用；访问密钥为管理凭证。请勿通过不可信 HTTP 网络分享。" />
        <label>网关地址<Input readOnly value={mobileUrl} /></label>
        <Button icon={<CopyOutlined />} onClick={() => void navigator.clipboard.writeText(mobileUrl)}>复制地址</Button>
        <label>访问密钥<Input.Password readOnly value={accessKey} /></label>
        <Button icon={<CopyOutlined />} onClick={() => void navigator.clipboard.writeText(accessKey)}>复制密钥</Button>
        <small>独立移动应用使用此地址和密钥连接实例后端（移动应用仍在开发中）。浏览器打开此地址进入 WebUI 管理台；公网连接请配置 HTTPS 或 VPN。</small>
      </div> : <Alert type="info" title="开启「允许局域网手机连接」并重启本机实例后，这里会显示连接信息。" /> },
      { key: "instance", label: "实例配置", children: <>
        <p>为当前实例配置默认模型连接；供应商密钥仅发送并保存在此实例，不写入桌面项目列表。其它编成、通道和安全策略在 Web 控制台维护。</p>
        {client && <div className="desk-model-setup">
          {error && <Alert type="error" title={error} closable onClose={() => setError("")} />}
          {readFailed && <Button onClick={() => void refreshProfiles()} loading={loading}>{t("compact.reload")}</Button>}
          <label>已有模型连接<Select aria-label="已有模型连接" disabled={busy || loading || readFailed} allowClear placeholder="添加新的模型连接" value={selected || undefined} options={profiles.map((profile) => ({ value: profile.id, label: `${profile.name} · ${profile.model}` }))} onChange={(id) => {
            if (safeToLeave()) chooseProfile(profiles.find(item => item.id === id));
          }} /></label>
          <label>连接名称<Input aria-label="连接名称" value={providerName} onChange={(e) => setProviderName(e.target.value)} /></label>
          <label>API 基址<Input aria-label="API 基址" placeholder="https://api.example.com/v1" value={baseUrl} onChange={(e) => setBaseUrl(e.target.value)} /></label>
          <label>默认模型<Input aria-label="默认模型" placeholder="模型 ID" value={model} onChange={(e) => setModel(e.target.value)} /></label>
          <label>API 密钥<Input.Password aria-label="模型 API 密钥" autoComplete="new-password" value={apiKey} onChange={(e) => setApiKey(e.target.value)} placeholder={selected ? "留空表示沿用实例中已保存的密钥" : "输入模型 API 密钥"} /></label>
          <div><Button type="primary" loading={busy && !dirty} disabled={dirty || loading || readFailed || !providerName.trim() || !baseUrl.trim() || !model.trim()} onClick={() => void saveProfile()}>保存并设为默认</Button>
            <Button style={{ marginLeft: 8 }} loading={busy} disabled={!selected} onClick={() => void testProfile()}>测试连接</Button></div>
          {profile && <section aria-label={t("compact.title")} style={{ minWidth: 0, borderTop: "1px solid #303441", marginTop: 8 }}>
            <h3>{t("compact.title")}</h3>
            <p>{t("compact.hint")}</p>
            <ModelCompactionHelp policies={policies} t={t} />
            {!entry ? <p>{t("compact.empty")}</p> : <>
              <Select aria-label={t("compact.select")} disabled={busy} value={modelIndex} onChange={setModelIndex} showSearch={{ optionFilterProp: "label" }}
                options={profile.models.map((row, i) => ({ value: i, label: row.model + " · " + policySummary(policies, row.model, t) }))} />
              <ModelCompactionEditor policies={policies} model={entry.model} issue={catalog.issues.get(modelIndex)} busy={busy || loading || readFailed} t={t} />
              {policyError && <Alert type="error" title={policyError} />}
              <Button type="primary" disabled={!policies.writable || !dirty || readFailed || loading || !!policyError} loading={busy && dirty}
                onClick={() => void savePolicy()}>{t("compact.save")}</Button>
            </>}
          </section>}
        </div>}
        {consoleUrl ? <Button onClick={() => {
          if (window.__TAURI__) void desktopInvoke("open_console", { url: consoleUrl });
          else window.open(consoleUrl, "_blank", "noopener,noreferrer");
        }}>打开实例控制台</Button> : <Alert type="info" title="请先连接实例" />}
      </> },
    ]} />
  </Modal>;
}
