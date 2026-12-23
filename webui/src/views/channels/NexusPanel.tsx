/** External-agent links, topology, and maintenance for remote gateways and local CLIs. */
import React, { useRef, useState } from "react";
import { Alert, Button, Card, Form, Input, Modal, Popconfirm, Segmented, Select, Space, Spin, Switch, Tag, message } from "antd";
import { BrandEmpty } from "../../components/BrandEmpty";
import { ApiOutlined, PlusOutlined, ReloadOutlined, SettingOutlined, UsergroupDeleteOutlined } from "@ant-design/icons";
import { api, type NexusLink } from "../../api";
import { NexusTopology } from "../../components/NexusTopology";
import { useT } from "../../i18n/core";
import { ConnectionDirectoryPanel } from "./ConnectionDirectoryPanel";
import type { ConnectionManagementState } from "./ConnectionRelationDialog";
import { pluginSourceRoute } from "./sourceNavigation";
import { PageToolbar, ReadState, ScopeBadge } from "../../components/PageState";
import { useReadResource } from "../../hooks/useReadResource";
import { confirmDiscard, useUnsavedChanges } from "../../settingsNavigation";
import { DevicePanel } from "./DevicePanel";
import { DeviceTopology, type DeviceScope } from "./DeviceFacts";
import { connectionViewKey } from "./connectionScope";
import { useExm } from "../../store";

// 连结体类别 → 资产灰阶语汇：仅 opencode（自研外部连结）保留品牌紫点缀，其余中性
const KIND_COLORS: Record<string, string | undefined> = {
  exmachina: undefined,
  opencode: "purple",
  codex: undefined,
  claude: undefined,
  custom: undefined,
};

const CLI_DEFAULTS: Record<string, string> = {
  opencode: "opencode run",
  codex: "codex exec",
  claude: "claude -p",
};

export function NexusPanel({ openDirectory = false }: { openDirectory?: boolean }): React.ReactElement {
  const t = useT();
  const [modal, setModal] = useState<{ link: NexusLink | null } | null>(null);
  const [probing, setProbing] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  // Keep the legacy topology as the default, but fetch only the selected view's endpoint.
  const [view, setView] = useState<"topo" | "list" | "directory">(openDirectory ? "directory" : "topo");
  const [edgeBusy, setEdgeBusy] = useState(false);
  const [sourceNavigation, setSourceNavigation] = useState<string | null>(null);
  const scope = useExm(connectionViewKey);
  const [deviceHint, setDeviceHint] = useState<{ id: string; scope: string | null }>();
  const [directoryState, setDirectoryState] = useState<ConnectionManagementState>({ dirty: false, busy: false });
  const [form] = Form.useForm<NexusLink>();
  const [search, setSearch] = useState("");
  const [dirty, setDirty] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const baseline = useRef("");
  const submitPending = useRef(false);
  useUnsavedChanges(Boolean(modal) && dirty, saving);
  const [devices, setDevices] = useState<DeviceScope | null>(null);
  const resource = useReadResource<{ links?: NexusLink[]; topology?: Awaited<ReturnType<typeof api.nexusGraph>> }>(
    JSON.stringify(["nexus", view, view === "topo" ? devices : null]), async () => {
    if (view === "list") return { links: (await api.nexusLinks()).links };
    if (view === "topo") return { topology: await api.nexusGraph(devices?.workspace) };
    return {};
  });
  const loading = resource.loading;
  const links = (resource.data?.links ?? []).filter((link) => sourceNavigation ? link.id === sourceNavigation :
    `${link.name} ${link.id} ${link.endpoint ?? ""} ${link.command ?? ""}`.toLocaleLowerCase().includes(search.trim().toLocaleLowerCase()));
  const topo = resource.data?.topology ?? { nodes: [], edges: [] };
  const edit = (link: NexusLink | null) => {
    if (saving) return;
    confirmDiscard(Boolean(modal) && dirty, () => {
      form.resetFields();
      form.setFieldsValue(link ? { ...link, apiKey: undefined } : { kind: "exmachina", enabled: true });
      baseline.current = JSON.stringify(form.getFieldsValue(true));
      setDirty(false); setSaveError(null); setModal({ link: link ? { ...link } : null });
    });
  };

  /** 拓扑详情面板解绑（PUT /nexus/edges unbind）——图与列表同源刷新 */
  const unbind = async (agentId: string, linkId: string) => {
    setEdgeBusy(true);
    try {
      await api.editNexusEdge("unbind", agentId, linkId);
      await resource.refresh();
    } catch (e) {
      message.error(String(e));
    } finally {
      setEdgeBusy(false);
    }
  };

  const probe = async (id: string) => {
    setProbing(id);
    try {
      const r = await api.probeNexusLink(id);
      if (r.ok) message.success(t("nexus.probeOk", { id }));
      else message.error(t("nexus.probeFail", { id, msg: r.message ?? "" }));
    } catch (e) {
      message.error(String(e));
    } finally {
      setProbing(null);
    }
  };

  const remove = async (id: string) => {
    try {
      await api.deleteNexusLink(id);
      message.success(t("nexus.deleted", { id }));
      await resource.refresh();
    } catch (e) {
      message.error(String(e));
    }
  };

  const submit = async () => {
    if (submitPending.current || !modal) return;
    submitPending.current = true;
    let v: NexusLink;
    try { v = await form.validateFields(); }
    catch { submitPending.current = false; return; }
    const snapshot = modal;
    setSaving(true);
    setSaveError(null);
    try {
      if (snapshot.link) {
        await api.saveNexusLink({ ...snapshot.link, ...v });
      } else {
        await api.saveNexusLink(v);
      }
      setDirty(false); setModal(null);
      await resource.refresh();
    } catch (e) {
      setSaveError(String(e));
    } finally {
      submitPending.current = false;
      setSaving(false);
    }
  };

  return (
    <div className="scope-managed-page nexus-panel">
      <ScopeBadge source="instance">{t("scope.instanceHint")}</ScopeBadge>
      <Alert
        type="warning"
        showIcon
        className="nexus-exp-alert app-banner"
        title={t("nexus.expTitle")}
        description={t("nexus.expDesc")}
        style={{ marginBottom: 12 }}
      />
      <PageToolbar>
        {/* 拓扑/列表切换（nexus-topology-admin）：默认拓扑（结构可读），列表保留管理操作 */}
        <Segmented
          value={view}
          disabled={saving || directoryState.busy}
          onChange={(v) => { if (!saving && !directoryState.busy) confirmDiscard(Boolean(modal) && dirty || directoryState.dirty, () => { setDirty(false); setModal(null); setView(v as "topo" | "list" | "directory"); }); }}
          options={[
            { value: "topo", label: t("nexus.viewTopo") },
            { value: "list", label: t("nexus.viewList") },
            { value: "directory", label: t("nexus.catalogTitle") },
          ]}
          style={{ marginBottom: 12 }}
        />
        {view !== "directory" && <Button aria-label={t("common.refresh")} icon={<ReloadOutlined />} onClick={() => void resource.refresh()}>{t("common.refresh")}</Button>}
        {view === "list" && <>
          <Input allowClear aria-label={t("common.search")} placeholder={t("common.search")} value={search}
            onChange={(event) => { setSourceNavigation(null); setSearch(event.target.value); }} />
          <Button icon={<PlusOutlined />} onClick={() => edit(null)}>{t("nexus.add")}</Button>
        </>}
      </PageToolbar>
      {view !== "directory" && <ReadState loading={loading} hasData={Boolean(resource.data)} error={resource.error} onRetry={() => void resource.refresh()} />}
      <Spin spinning={loading}>
        {view === "directory" ? (
          <ConnectionDirectoryPanel onManagementStateChange={setDirectoryState} onOpenSource={(surface, sourceId) => {
            // Navigation only: the existing Nexus source editor remains in the legacy list.
            // No probe, mutation, target change, or remote action is triggered here.
            if (surface === "nexus_links") {
              setSourceNavigation(sourceId);
              setSearch(sourceId);
              setView("list");
            } else if (surface === "plugins") {
              location.hash = pluginSourceRoute(sourceId);
            } else if (surface === "device_pairing" || surface === "device_registration") {
              setDeviceHint({ id: sourceId, scope });
            }
          }} />
        ) : view === "topo" ? (
          <>
            <NexusTopology nodes={topo.nodes} edges={topo.edges} onUnbind={(a, l) => void unbind(a, l)} busy={edgeBusy} />
            {devices && resource.hasData && resource.data?.topology && <DeviceTopology key={`${devices.workspace}:${devices.session}:${devices.revision}`}
              scope={devices} nodes={resource.data.topology.deviceNodes} />}
          </>
        ) : (
          <>
            {sourceNavigation && <Alert
              type="info"
              showIcon
              title={t("nexus.catalogLegacySourceSelected", { id: sourceNavigation })}
              style={{ marginBottom: 12, overflowWrap: "anywhere" }}
              closable
              onClose={() => { setSourceNavigation(null); setSearch(""); }}
            />}
            {links.length === 0 && !loading && !resource.error ? (
              <BrandEmpty description={search ? t("ux.noResults") : t("nexus.empty")} className="pane-empty" />
            ) : (
              <div className="nexus-links">
                {links.map((l) => (
                  <Card key={l.id} size="small" className="hud nexus-link-card">
                    <div className="nexus-link-row">
                      <Tag color={l.enabled ? KIND_COLORS[l.kind] : undefined}>{t("nexus.kind." + l.kind)}</Tag>
                      <b>{l.name}</b>
                      <span className="mono dim">{l.id}</span>
                      {(l.endpoint || l.command || CLI_DEFAULTS[l.kind]) && (
                        <span className="dim mono nexus-endpoint">{l.endpoint || l.command || CLI_DEFAULTS[l.kind]}</span>
                      )}
                      <Space size={4} wrap style={{ marginLeft: "auto" }}>
                        {!l.enabled && <Tag>disabled</Tag>}
                        <Button
                          size="small"
                          loading={probing === l.id}
                          icon={<ApiOutlined />}
                          onClick={() => void probe(l.id)}
                           title={t("nexus.probe")}
                           aria-label={t("nexus.probe")}
                        />
                        <Button
                          size="small"
                          icon={<SettingOutlined />}
                          aria-label={t("common.edit")}
                          onClick={() => edit(l)}
                        />
                        <Popconfirm title={t("nexus.delConfirm", { name: l.name })} onConfirm={() => void remove(l.id)}>
                          <Button size="small" danger aria-label={t("common.delete")} icon={<UsergroupDeleteOutlined />} />
                        </Popconfirm>
                      </Space>
                    </div>
                  </Card>
                ))}
              </div>
            )}
          </>
        )}
      </Spin>
      <DevicePanel onScope={setDevices} hint={deviceHint?.scope === scope ? deviceHint : undefined} />

      <Modal
        open={modal !== null}
        title={modal?.link ? t("nexus.editTitle", { name: modal.link.name }) : t("nexus.add")}
        onCancel={() => { if (!saving) confirmDiscard(dirty, () => { setDirty(false); setModal(null); }); }}
        onOk={() => void submit()}
        confirmLoading={saving}
        okText={t("common.save")}
        destroyOnHidden
        forceRender
      >
        <ScopeBadge source={modal?.link ? "bound" : "instance"} value={modal?.link?.id} />
        <ReadState loading={false} hasData={false} error={saveError} />
        <Form form={form} disabled={saving} layout="vertical" initialValues={{ kind: "exmachina" }} onValuesChange={() => setDirty(JSON.stringify(form.getFieldsValue(true)) !== baseline.current)} onFinish={() => void submit()}>
          <Form.Item name="id" label={t("nexus.f.id")} rules={[{ required: true }, { pattern: /^[A-Za-z0-9_-]{1,48}$/, message: t("groups.idPattern") }]}>
            <Input placeholder={t("nexus.f.idPh")} disabled={modal?.link != null} />
          </Form.Item>
          <Form.Item name="name" label={t("nexus.f.name")} rules={[{ required: true }]}>
            <Input placeholder={t("nexus.f.namePh")} />
          </Form.Item>
          <Form.Item name="kind" label={t("nexus.f.kind")} rules={[{ required: true }]}>
            <Select
              options={[
                { value: "exmachina", label: t("nexus.kind.exmachina") },
                { value: "opencode", label: t("nexus.kind.opencode") },
                { value: "codex", label: t("nexus.kind.codex") },
                { value: "claude", label: t("nexus.kind.claude") },
                { value: "custom", label: t("nexus.kind.custom") },
              ]}
            />
          </Form.Item>
          <Form.Item noStyle shouldUpdate={(a, b) => a.kind !== b.kind}>
            {({ getFieldValue }) => {
              const kind = getFieldValue("kind") as string;
              if (kind === "exmachina") {
                return (
                  <>
                    <Form.Item name="endpoint" label={t("nexus.f.endpoint")} rules={[{ required: true, whitespace: true, message: t("nexus.f.endpointReq") }]}>
                      <Input placeholder="http://192.168.2.10:4173" />
                    </Form.Item>
                    <Form.Item name="apiKey" label={t("nexus.f.apiKey")} extra={t("nexus.f.apiKeyExtra")}>
                      <Input.Password placeholder="******" />
                    </Form.Item>
                  </>
                );
              }
              if (kind === "custom") {
                return (
                  <Form.Item name="command" label={t("nexus.f.command")} extra={t("nexus.f.commandExtra")} rules={[{ required: true, whitespace: true, message: t("nexus.f.commandReq") }]}>
                    <Input placeholder="my-agent --task" />
                  </Form.Item>
                );
              }
              const defaultCommand = CLI_DEFAULTS[kind];
              if (!defaultCommand) return null;
              return (
                <>
                  <Alert
                    type="info"
                    showIcon
                    className="nexus-cli-hint"
                    title={t("nexus.cliHint", { cmd: defaultCommand })}
                  />
                  <Form.Item
                    name="command"
                    label={t("nexus.f.commandOverride")}
                    extra={t("nexus.f.commandOverrideExtra", { cmd: defaultCommand })}
                  >
                    <Input placeholder={defaultCommand} />
                  </Form.Item>
                </>
              );
            }}
          </Form.Item>
          <Form.Item name="enabled" label={t("nexus.f.enabled")} valuePropName="checked" extra={t("nexus.f.enabledExtra")} initialValue={true}>
            <Switch />
          </Form.Item>
        </Form>
      </Modal>
    </div>
  );
}
