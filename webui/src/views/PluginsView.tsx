/** 插件管理：四层扩展模型（数据/声明式/进程/内置）的统一管理面 + 索引目录安装流 */
import React, { useEffect, useRef, useState } from "react";
import {
  Alert,
  Button,
  Card,
  Descriptions,
  Drawer,
  Input,
  Popconfirm,
  Space,
  Spin,
  Switch,
  Table,
  Tag,
  Typography,
  message,
} from "antd";
import { CloudDownloadOutlined, ReloadOutlined, SearchOutlined } from "@ant-design/icons";
import { api, type PluginDetail, type PluginSummary } from "../api";
import { PageHeader } from "../components/PageHeader";
import { BrandEmpty } from "../components/BrandEmpty";
import { MaskedPasswordInput } from "../components/MaskedInput";
import { useT } from "../i18n/core";
import { PageToolbar, ReadState, ScopeBadge } from "../components/PageState";
import { useReadResource } from "../hooks/useReadResource";
import { confirmDiscard, useUnsavedChanges } from "../settingsNavigation";
import { useIsNarrow } from "../useIsNarrow";
import { pluginSourceFromHash } from "./channels/sourceNavigation";

/** 形态 → 标签色 */
// 表单类别 → 资产灰阶语汇：仅 process（可执行体）保留品牌紫点缀，其余中性
const FORM_COLOR: Record<string, string | undefined> = {
  builtin: undefined,
  process: "purple",
  declarative: undefined,
  virtual: undefined,
  unknown: undefined,
};

const FORM_LABEL: Record<string, string> = {
  builtin: "内置",
  process: "进程",
  declarative: "声明式",
  virtual: "虚拟",
  unknown: "未知",
};

/** 索引状态 → 文案/色 */
/** 索引状态 → i18n key / 色 */
// 索引状态 → 文案/色：状态语义色仅留 green（可装）/red（不兼容）两个真状态，其余中性
const INDEX_STATUS: Record<string, { key: string; color?: string }> = {
  available: { key: "plugins.catalog.available", color: undefined },
  installed: { key: "plugins.catalog.installed", color: undefined },
  updatable: { key: "plugins.catalog.updatable", color: "processing" },
  incompatible: { key: "plugins.catalog.incompatible", color: "red" },
};

export function PluginsView({ sourceRoute = location.hash }: { sourceRoute?: string }): React.ReactElement {
  const t = useT();
  const [detail, setDetail] = useState<PluginDetail | null>(null);
  const [detailOpen, setDetailOpen] = useState(false);
  const [toggling, setToggling] = useState<string | null>(null);
  // 索引目录（plugin-ecosystem 3.4）
  const [search, setSearch] = useState("");
  const [installing, setInstalling] = useState<string | null>(null);
  // 凭据表单（详情抽屉内）
  const [credForm, setCredForm] = useState<Record<string, string>>({});
  const [credFields, setCredFields] = useState<{ key: string; label: string; sensitive: boolean }[]>([]);
  const [savingCreds, setSavingCreds] = useState(false);
  const [sourceNavigation, setSourceNavigation] = useState(() => pluginSourceFromHash(sourceRoute));
  const [installedSearch, setInstalledSearch] = useState(() => sourceNavigation ?? "");
  const [credentialsDirty, setCredentialsDirty] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [detailId, setDetailId] = useState<string | null>(null);
  const detailSequence = useRef(0);
  const pendingCredentials = useRef(false);
  const narrow = useIsNarrow();
  useEffect(() => () => { ++detailSequence.current; }, []);
  useUnsavedChanges(detailOpen && credentialsDirty, savingCreds);
  const installed = useReadResource("plugins", api.plugins);
  const catalog = useReadResource("plugin-index", api.pluginIndex);
  const plugins = installed.data?.plugins ?? [];
  const indexEntries = catalog.data?.entries ?? [];
  const loading = installed.loading;
  const indexLoading = catalog.loading;
  const load = installed.refresh;
  const loadIndex = catalog.refresh;

  const toggle = async (id: string, enabled: boolean) => {
    setToggling(id);
    try {
      await api.setPluginEnabled(id, enabled);
      message.success(enabled ? `已启用 ${id}` : `已禁用 ${id}`);
      await load();
    } catch (e) {
      message.error(String(e));
    } finally {
      setToggling(null);
    }
  };

  const remove = async (id: string) => {
    if (savingCreds) return;
    try {
      await api.deletePlugin(id);
      message.success(`已卸载 ${id}`);
      ++detailSequence.current;
      setCredentialsDirty(false); setDetailOpen(false);
      await Promise.all([load(), loadIndex()]);
    } catch (e) {
      message.error(String(e));
    }
  };

  // 索引安装/更新（source = 索引 id；updatable 走 overwrite 语义）
  const installFromIndex = async (id: string, overwrite: boolean) => {
    setInstalling(id);
    try {
      const r = await api.installPlugin(id, overwrite);
      message.success(t("plugins.installed", { id: r.id, v: r.version }));
      await Promise.all([load(), loadIndex()]);
    } catch (e) {
      message.error(String(e));
    } finally {
      setInstalling(null);
    }
  };

  const updateFromIndex = async (id: string) => {
    setInstalling(id);
    try {
      const r = await api.updatePlugin(id);
      if (r.updated) message.success(r.message);
      else message.info(r.message);
      await Promise.all([load(), loadIndex()]);
    } catch (e) {
      message.error(String(e));
    } finally {
      setInstalling(null);
    }
  };

  // 详情抽屉打开：拉详情 + 凭据区（含清单声明的键位）
  const loadDetail = async (id: string) => {
    const request = ++detailSequence.current;
    setDetailId(id); setDetailOpen(true); setDetailLoading(true); setDetailError(null); setSaveError(null);
    if (detail?.id !== id) { setDetail(null); setCredForm({}); setCredFields([]); }
    try {
      const [d, cr] = await Promise.all([api.pluginDetail(id), api.pluginCredentials(id)]);
      if (request !== detailSequence.current) return;
      setDetail(d);
      // 凭据键位：清单 channel.credentials（或 manifest 凭据声明）+ 已配置键
      const fields: { key: string; label: string; sensitive: boolean }[] = [];
      const m = d.manifest as {
        channel?: { credentials?: { key: string; label?: string; sensitive?: boolean }[] };
      };
      for (const c of m.channel?.credentials ?? []) {
        fields.push({ key: c.key, label: c.label || c.key, sensitive: !!c.sensitive });
      }
      // 已配置凭据回显（掩码值直接展示——提交时掩码串不覆盖真值）
      setCredForm({ ...(cr.credentials ?? {}) });
        // 配置了但清单未声明的键也展示（数据面完整）
        for (const k of Object.keys(cr.credentials ?? {})) {
          if (!fields.some((f) => f.key === k)) {
            fields.push({ key: k, label: k, sensitive: true });
          }
        }
      setCredFields(fields);
      setCredentialsDirty(false);
    } catch (e) {
      if (request === detailSequence.current) setDetailError(String(e));
    } finally { if (request === detailSequence.current) setDetailLoading(false); }
  };
  const openDetail = (id: string) => { if (!savingCreds) confirmDiscard(detailOpen && credentialsDirty, () => { void loadDetail(id); }); };

  const saveCreds = async (id: string) => {
    if (pendingCredentials.current || detailLoading || detailError) return;
    pendingCredentials.current = true;
    setSavingCreds(true);
    setSaveError(null);
    try {
      await api.setPluginCredentials(id, credForm);
      message.success(t("plugins.credentials.saved"));
      setCredentialsDirty(false);
      setDetailOpen(false);
    } catch (e) {
      setSaveError(String(e));
      message.error(String(e));
    } finally {
      pendingCredentials.current = false;
      setSavingCreds(false);
    }
  };

  const capabilityTags = (p: PluginSummary) => {
    const tags: React.ReactNode[] = [];
    if (p.capabilities?.tools)
      tags.push(
        <Tag key="t" color="geekblue">
          {`工具 ×${p.capabilities.tools}`}
        </Tag>,
      );
    // 进程形态：握手发现的工具在列表直接展示（manifest 内联计数为 0）
    if (p.form === "process" && p.toolsSnapshot && p.toolsSnapshot.length > 0)
      tags.push(
        <Tag key="snap" color="geekblue">
          {`工具 ×${p.toolsSnapshot.length}`}
        </Tag>,
      );
    if (p.capabilities?.channel)
      tags.push(
        <Tag key="ch" color="geekblue">
          {`通道 ${p.capabilities.channel.kinds.join("/")}`}
        </Tag>,
      );
    if (p.capabilities?.watch) tags.push(<Tag key="watch" color="green">轮询</Tag>);
    if (p.capabilities?.resources)
      tags.push(<Tag key="res">{`资源 ×${p.capabilities.resources}`}</Tag>);
    if (p.capabilities?.process) tags.push(<Tag key="proc" color="orange">独立进程</Tag>);
    return tags;
  };

  const visiblePlugins = plugins.filter((plugin) => sourceNavigation ? plugin.id === sourceNavigation :
    `${plugin.id} ${plugin.name} ${plugin.description}`.toLocaleLowerCase().includes(installedSearch.trim().toLocaleLowerCase()));
  const filteredIndex = indexEntries.filter((e) => {
    const q = search.trim().toLowerCase();
    if (!q) return true;
    return (
      e.id.toLowerCase().includes(q) ||
      e.name.toLowerCase().includes(q) ||
      e.description.toLowerCase().includes(q)
    );
  });

  return (
    <div className="view-scroll scope-managed-page plugins-pane">
      <PageHeader
        title={t("plugins.title")}
        scope={<ScopeBadge source="instance">{t("scope.pluginVisibility")}</ScopeBadge>}
        actions={
          <Button icon={<ReloadOutlined />} onClick={() => { void load(); void loadIndex(); }} loading={loading}>
            {t("common.refresh")}
          </Button>
        }
      />
      <PageToolbar><Input allowClear aria-label={t("common.search")} placeholder={t("common.search")} value={installedSearch}
        onChange={(event) => { setSourceNavigation(null); setInstalledSearch(event.target.value); }} /></PageToolbar>
      {sourceNavigation && <Alert type="info" showIcon title={t("nexus.catalogPluginSourceSelected", { id: sourceNavigation })}
        action={<Button href="#/nexus/directory">{t("nexus.catalogReturn")}</Button>} />}
      <ReadState loading={loading} hasData={Boolean(installed.data)} error={installed.error} onRetry={() => void load()} />
      <Spin spinning={loading}>
        {visiblePlugins.length === 0 && !loading && !installed.error ? (
          <BrandEmpty description={installedSearch ? t("ux.noResults") : "plugins/ 目录为空——从下方目录安装，或放入插件包"} className="pane-empty" />
        ) : (
          <div className="card-grid">
            {visiblePlugins.map((p) => (
              <Card
                key={p.id}
                title={
                  <Space>
                    <span>{p.name || p.id}</span>
                    <Tag color={FORM_COLOR[p.form] ?? "default"}>
                      {FORM_LABEL[p.form] ?? p.form}
                    </Tag>
                    {!p.enabled && <Tag>已禁用</Tag>}
                    {p.error && <Tag color="red">错误</Tag>}
                  </Space>
                }
                extra={
                  <Space>
                    <Switch
                      checked={p.enabled}
                      aria-label={`${t("plugins.title")} · ${p.id}`}
                      loading={toggling === p.id}
                      disabled={p.form === "virtual"}
                      onChange={(v) => void toggle(p.id, v)}
                    />
                    <Button size="small" onClick={() => void openDetail(p.id)}>
                      详情
                    </Button>
                  </Space>
                }
              >
                <Space orientation="vertical" size={4}>
                  <Typography.Text type="secondary">{p.description || p.id}</Typography.Text>
                  <Space size={4} wrap>
                    {p.version && <Tag>{`v${p.version}`}</Tag>}
                    <>{capabilityTags(p)}</>
                  </Space>
                  {p.error && (
                    <details><summary>{t("read.details")}</summary><div className="page-full-text">{p.error}</div></details>
                  )}
                </Space>
              </Card>
            ))}
          </div>
        )}
      </Spin>

      {/* 索引目录（plugin-ecosystem）：拉取/搜索/一键安装更新 */}
      <div style={{ marginTop: 24 }}>
        <PageHeader
          title={t("plugins.catalog")}
          scope={<ScopeBadge source="instance" />}
          actions={
            <Space wrap>
              <Input
                allowClear
                prefix={<SearchOutlined />}
                placeholder={t("plugins.catalog.searchPh")}
                aria-label={t("plugins.catalog.searchPh")}
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                style={{ width: "min(220px, 100%)" }}
              />
              <Button
                icon={<CloudDownloadOutlined />}
                onClick={() => void loadIndex()}
                loading={indexLoading}
              >
                {t("plugins.catalog.refresh")}
              </Button>
            </Space>
          }
        />
        <ReadState loading={indexLoading} hasData={Boolean(catalog.data)} error={catalog.error} onRetry={() => void loadIndex()} />
        {filteredIndex.length === 0 && !indexLoading && !catalog.error ? (
          <BrandEmpty description={search ? t("plugins.catalog.noMatch") : t("plugins.catalog.empty")} className="pane-empty" />
        ) : (
          <Table
            rowKey="id"
            size="small"
            loading={indexLoading}
            dataSource={filteredIndex}
            pagination={{ pageSize: 20, hideOnSinglePage: true }}
            scroll={{ x: 600 }}
            columns={[
              {
                title: "插件",
                key: "plugin",
                render: (_, e) => (
                  <Space orientation="vertical" size={0}>
                    <Space size={8}>
                      <Typography.Text strong>{e.name || e.id}</Typography.Text>
                      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                        {e.id}
                      </Typography.Text>
                    </Space>
                    {e.description && (
                      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                        {e.description}
                      </Typography.Text>
                    )}
                  </Space>
                ),
              },
              {
                title: "版本",
                key: "version",
                width: 140,
                render: (_, e) => (
                  <Space orientation="vertical" size={0}>
                    <span>{`v${e.version}`}</span>
                    {e.localVersion && (
                      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                        {t("plugins.catalog.localVer", { v: e.localVersion })}
                      </Typography.Text>
                    )}
                    {e.exmMin && (
                      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                        {t("plugins.catalog.exmMin", { v: e.exmMin })}
                      </Typography.Text>
                    )}
                  </Space>
                ),
              },
              {
                title: "状态",
                dataIndex: "status",
                width: 110,
                render: (s: string) => {
                  const meta = INDEX_STATUS[s];
                  return meta ? (
                    <Tag color={meta.color}>{t(meta.key)}</Tag>
                  ) : (
                    <Tag>{s}</Tag>
                  );
                },
              },
              {
                title: "操作",
                key: "actions",
                width: 140,
                render: (_, e) => {
                  if (e.status === "installed")
                    return (
                      <Button size="small" disabled>
                        {t("plugins.catalog.latest")}
                      </Button>
                    );
                  if (e.status === "incompatible")
                    return (
                      <Button size="small" disabled>
                        {t("plugins.catalog.hostLow")}
                      </Button>
                    );
                  if (e.status === "updatable")
                    return (
                      <Popconfirm title={t("plugins.confirmInstall")} description={`${e.id} · ${e.version}`} onConfirm={() => updateFromIndex(e.id)}>
                      <Button
                        size="small"
                        type="primary"
                        loading={installing === e.id}
                      >
                        {t("plugins.catalog.update")}
                      </Button>
                      </Popconfirm>
                    );
                  return (
                    <Popconfirm title={t("plugins.confirmInstall")} description={`${e.id} · ${e.version}`} onConfirm={() => installFromIndex(e.id, false)}>
                    <Button
                      size="small"
                      type="primary"
                      loading={installing === e.id}
                    >
                      {t("plugins.catalog.install")}
                    </Button>
                    </Popconfirm>
                  );
                },
              },
            ]}
          />
        )}
      </div>

      {/* 详情抽屉：清单/健康/快照/来源 + 凭据表单 */}
      <Drawer
        title={
          detail ? (
            <Space>
              <span>{detail.name || detail.id}</span>
              <Tag color={FORM_COLOR[detail.form] ?? "default"}>
                {FORM_LABEL[detail.form] ?? detail.form}
              </Tag>
            </Space>
          ) : (
            ""
          )
        }
        open={detailOpen}
        onClose={() => { if (!savingCreds) confirmDiscard(credentialsDirty, () => { ++detailSequence.current; setDetailOpen(false); }); }}
        size={narrow ? "100%" : 520}
        destroyOnHidden
      >
        <ScopeBadge source="bound" value={detailId}>{t("scope.instanceHint")}</ScopeBadge>
        <ReadState loading={detailLoading} hasData={Boolean(detail)} error={detailError} onRetry={detailId ? () => openDetail(detailId) : undefined} />
        <ReadState loading={false} hasData={false} error={saveError} />
        {detail && (
          <Space orientation="vertical" size={16} style={{ width: "100%" }}>
            <Descriptions
              column={1}
              size="small"
              bordered
              items={[
                { key: "id", label: "id", children: detail.id },
                { key: "ver", label: "版本", children: detail.version || "-" },
                { key: "form", label: "形态", children: FORM_LABEL[detail.form] ?? detail.form },
                { key: "health", label: "健康", children: detail.health },
                ...(detail.error
                  ? [{ key: "err", label: "错误", children: detail.error }]
                  : []),
                ...(detail.toolsSnapshot && detail.toolsSnapshot.length > 0
                  ? [
                      {
                        key: "snap",
                        label: t("plugins.detail.snapshot"),
                        children: detail.toolsSnapshot.join("、"),
                      },
                    ]
                  : []),
                ...(detail.installation
                  ? [
                      {
                        key: "src",
                        label: t("plugins.detail.source"),
                        children: `${detail.installation.kind}：${detail.installation.url}${
                          detail.installation.subdir ? `（子目录 ${detail.installation.subdir}）` : ""
                        }`,
                      },
                    ]
                  : []),
              ]}
            />
            {/* 凭据表单：键位来自清单声明 + 已配置键；敏感值回显掩码、掩码直存不覆盖 */}
            <Card
              size="small"
              title={t("plugins.credentials")}
              extra={
                detail.credentialsConfigured ? (
                  <Tag color="green">{t("plugins.credentials.configured")}</Tag>
                ) : (
                  <Tag>{t("plugins.credentials.none")}</Tag>
                )
              }
            >
              {credFields.length === 0 ? (
                <Typography.Text type="secondary">
                  {t("plugins.credentials.noFields")}
                </Typography.Text>
              ) : (
                <Space orientation="vertical" size={8} style={{ width: "100%" }}>
                  {credFields.map((f) => (
                    <Space key={f.key} orientation="vertical" size={2} style={{ width: "100%" }}>
                      <Typography.Text style={{ fontSize: 12 }}>
                        {f.label}
                        {f.sensitive ? t("plugins.credentials.sensitive") : ""}
                      </Typography.Text>
                      <MaskedPasswordInput
                        disabled={savingCreds || detailLoading || Boolean(detailError)}
                        aria-label={f.label}
                        value={credForm[f.key] ?? ""}
                        placeholder={f.sensitive ? t("plugins.credentials.phSensitive") : ""}
                        onChange={(e) => { setCredForm({ ...credForm, [f.key]: e.target.value }); setCredentialsDirty(true); }}
                      />
                    </Space>
                  ))}
                  <Button
                    aria-label={t("plugins.credentials.save")}
                    aria-busy={savingCreds}
                    type="primary"
                    size="small"
                    loading={savingCreds}
                    disabled={!credentialsDirty || detailLoading || Boolean(detailError)}
                    onClick={() => void saveCreds(detail.id)}
                  >
                    {t("plugins.credentials.save")}
                  </Button>
                  <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                    {t("plugins.credentials.hint")}
                  </Typography.Text>
                </Space>
              )}
            </Card>
            <Space>
              {detail.form !== "builtin" && detail.form !== "virtual" && (
                <Popconfirm title={`确认卸载 ${detail.id}？目录与来源记录将一并清理。`} onConfirm={() => void remove(detail.id)}>
                  <Button danger>
                    卸载
                  </Button>
                </Popconfirm>
              )}
              {detail.installation && (
                <Popconfirm title={t("plugins.confirmInstall")} description={detail.id} onConfirm={() => updateFromIndex(detail.id)}>
                <Button disabled={savingCreds} loading={installing === detail.id}>
                  {t("plugins.detail.checkUpdate")}
                </Button>
                </Popconfirm>
              )}
            </Space>
          </Space>
        )}
      </Drawer>
    </div>
  );
}
