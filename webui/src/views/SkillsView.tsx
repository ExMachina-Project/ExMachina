/** 技能包管理：派发时按触发词自动携带的指令包（数据化技能，热装载） */
import React, { useRef, useState } from "react";
import {
  Button,
  Card,
  Form,
  Input,
  Modal,
  Popconfirm,
  Space,
  Spin,
  Table,
  Tag,
  Tooltip,
  message,
} from "antd";
import { BrandEmpty } from "../components/BrandEmpty";
import { HistoryOutlined, PlusOutlined, ReloadOutlined } from "@ant-design/icons";
import {
  api,
  type SkillDef,
  type SkillHistoryRow,
} from "../api";
import { PageHeader } from "../components/PageHeader";
import { tr, useT } from "../i18n/core";
import { ReadState, ScopeBadge, PageToolbar } from "../components/PageState";
import { OperationFilter, useOperationFilter } from "../components/OperationFilter";
import { useReadResource } from "../hooks/useReadResource";
import { confirmDiscard, useUnsavedChanges } from "../settingsNavigation";

export function SkillsView(): React.ReactElement {
  const t = useT();
  const [modal, setModal] = useState(false);
  const [saving, setSaving] = useState(false);
  const [editing, setEditing] = useState<SkillDef | null>(null);
  const [importOpen, setImportOpen] = useState(false);
  const [importText, setImportText] = useState("");
  const [importing, setImporting] = useState(false);
  const [exportFor, setExportFor] = useState<string | null>(null);
  const [exportText, setExportText] = useState("");
  const [exportLoading, setExportLoading] = useState(false);
  const [form] = Form.useForm();
  // 版本链（capability-parity 6.5 / 6.6）：删除后技能从列表消失，「回滚恢复」入口靠已删除清单
  const [historyFor, setHistoryFor] = useState<{ id: string; name: string } | null>(null);
  const [history, setHistory] = useState<SkillHistoryRow[]>([]);
  const [historyCurrent, setHistoryCurrent] = useState<number | null>(null);
  const [historyLoading, setHistoryLoading] = useState(false);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [historyHasSnapshot, setHistoryHasSnapshot] = useState(false);
  const historyId = useRef<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [search, setSearch] = useState("");
  const [dirty, setDirty] = useState(false);
  const historySequence = useRef(0);
  const submitting = useRef(false);
  const importingRef = useRef(false);
  const mutation = useRef(false);
  const exportSequence = useRef(0);
  useUnsavedChanges((modal && dirty) || (importOpen && importText.length > 0));
  const filter = useOperationFilter("all");
  const resource = useReadResource("skills", async () => {
    const [skills, deleted] = await Promise.all([api.skills(), api.deletedSkills()]);
    return { skills, deleted: deleted.skills };
  });
  const skills = resource.data?.skills ?? [];
  const deleted = resource.data?.deleted ?? [];
  const loading = resource.loading;
  const load = resource.refresh;
  const members = useReadResource(`skill-applicability:${filter.queryKey}`, () => api.agents(filter.binding ?? ""), filter.enabled && Boolean(filter.binding));
  const identifiers = filter.binding?.startsWith("single:") ? [filter.binding.slice(7)] : (members.data ?? []).map((agent) => agent.identifier);
  const shownSkills = skills.filter((skill) => `${skill.name} ${skill.id} ${skill.description} ${skill.triggers.join(" ")}`.toLocaleLowerCase().includes(search.trim().toLocaleLowerCase())
    && (filter.selection === "all" || (members.hasData && (skill.agents.length === 0 || identifiers.some((id) => skill.agents.includes(id))))));

  const openHistory = async (id: string, name: string) => {
    const request = ++historySequence.current;
    setHistoryFor({ id, name });
    if (historyId.current !== id) { setHistory([]); setHistoryCurrent(null); setHistoryHasSnapshot(false); }
    historyId.current = id;
    setHistoryLoading(true);
    setHistoryError(null);
    try {
      const r = await api.skillVersions(id);
      if (request !== historySequence.current) return;
      setHistory(r.versions);
      setHistoryCurrent(r.current);
      setHistoryHasSnapshot(true);
      setHistoryFor({ id, name: r.versions.at(-1)?.name ?? name });
    } catch (e) {
      if (request !== historySequence.current) return;
      setHistoryError(String(e));
    } finally {
      if (request === historySequence.current) setHistoryLoading(false);
    }
  };

  const rollback = async (id: string, to: number) => {
    if (mutation.current) return;
    mutation.current = true;
    const request = historySequence.current;
    setBusyId(id);
    try {
      const r = await api.rollbackSkill(id, to);
      message.success(tr("skills.rollbackDone", { to, v: r.version }));
      const [h] = await Promise.all([api.skillVersions(id), load()]);
      if (request === historySequence.current) {
        setHistory(h.versions);
        setHistoryCurrent(h.current);
        setHistoryHasSnapshot(true);
      }
    } catch (e) {
      message.error(tr("common.opFailed", { err: String(e) }));
    } finally {
      setBusyId(null);
      mutation.current = false;
    }
  };

  const submit = async () => {
    if (submitting.current) return;
    submitting.current = true;
    let v;
    try { v = await form.validateFields(); } catch { submitting.current = false; return; }
    setSaving(true);
    try {
      const content = {
        id: v.id,
        name: v.name,
        description: v.description ?? "",
        triggers: (v.triggers ?? "").split(/[,，]/).map((s: string) => s.trim()).filter(Boolean),
        instructions: v.instructions,
        agents: (v.agents ?? "").split(/[,，]/).map((s: string) => s.trim()).filter(Boolean),
        requiredTools: (v.requiredTools ?? "").split(/[,，]/).map((s: string) => s.trim()).filter(Boolean),
        dependencies: (v.dependencies ?? "").split(/[,，]/).map((s: string) => s.trim()).filter(Boolean),
      };
      if (editing) {
        const written = await api.updateSkill(editing.id, {
          // 编辑ID是冻结的表单归属；切换适用对象筛选器不更改它，不提交source/visibility。
          expectedVersion: editing.version ?? 0,
          name: content.name, description: content.description, instructions: content.instructions,
          triggers: v.triggers === editing.triggers.join(", ") ? undefined : content.triggers,
          agents: editing.visibility?.kind === "scoped" || v.agents === editing.agents.join(", ") ? undefined : content.agents,
          requiredTools: v.requiredTools === (editing.requiredTools ?? []).join(", ") ? undefined : content.requiredTools,
          dependencies: v.dependencies === (editing.dependencies ?? []).join(", ") ? undefined : content.dependencies,
        });
        message.success(t("skills.updated", { id: written.id, v: written.version ?? 0 }));
      } else {
        await api.createSkill(content);
        message.success(t("skills.created", { id: v.id }));
      }
      setModal(false);
      setDirty(false);
      form.resetFields();
      await load();
    } catch (e) {
      message.error(t(editing ? "common.saveFailed" : "skills.createFailed", { err: String(e) }));
    } finally {
      submitting.current = false;
      setSaving(false);
    }
  };

  const remove = async (id: string) => {
    if (mutation.current) return;
    mutation.current = true;
    setBusyId(id);
    try {
      await api.deleteSkill(id);
      message.success(t("skills.deleted", { id }));
      await load();
    } catch (e) {
      message.error(t("skills.deleteFailed", { err: String(e) }));
    } finally {
      mutation.current = false;
      setBusyId(null);
    }
  };

  const scopeTag = (skill: Pick<SkillDef, "visibility" | "source">) =>
    skill.visibility?.kind === "scoped" ? (
      <Tooltip title={t("skills.privateScopeHint")}><Tag color="gold">{t(skill.visibility.binding.sessionOnly ? "skills.sessionScope" : "skills.privateScope")}</Tag></Tooltip>
    ) : !skill.visibility && skill.source?.trim().toLocaleLowerCase() === "learning" ? (
      <Tag color="red">{t("skills.unresolvedScope")}</Tag>
    ) : <Tag>{t("skills.globalScope")}</Tag>;

  const openEditor = (skill: SkillDef | null) => {
    setEditing(skill);
    form.resetFields();
    if (skill) form.setFieldsValue({ id: skill.id, name: skill.name, description: skill.description,
      triggers: skill.triggers.join(", "), agents: skill.agents.join(", "), instructions: skill.instructions,
      requiredTools: (skill.requiredTools ?? []).join(", "), dependencies: (skill.dependencies ?? []).join(", ") });
    setDirty(false);
    setModal(true);
  };

  const importSkill = async () => {
    if (importingRef.current) return;
    if (new TextEncoder().encode(importText).length > 512 * 1024) {
      message.error(t("skills.importTooLarge")); return;
    }
    importingRef.current = true;
    setImporting(true);
    try {
      const written = await api.importSkill(importText);
      message.success(t("skills.updated", { id: written.id, v: written.version ?? 0 }));
      setImportOpen(false); setImportText("");
      await load();
    } catch (e) {
      message.error(t("common.opFailed", { err: String(e) }));
    } finally {
      importingRef.current = false; setImporting(false);
    }
  };

  const exportSkill = async (id: string) => {
    const request = ++exportSequence.current;
    setExportFor(id); setExportText(""); setExportLoading(true);
    try {
      const raw = await api.exportSkill(id);
      if (request === exportSequence.current) setExportText(raw);
    } catch (e) {
      if (request === exportSequence.current) {
        message.error(t("common.loadFailed", { err: String(e) })); setExportFor(null);
      }
    } finally {
      if (request === exportSequence.current) setExportLoading(false);
    }
  };

  return (
    <div className="pane-wrap skills-pane scope-managed-page">
      <PageHeader
        en="SKILLS"
        title={t("nav.skills")}
        desc={t("skills.desc")}
        scope={<ScopeBadge source="instance">{t("scope.applicabilityHint")}</ScopeBadge>}
        actions={
          <>
            <Button type="primary" icon={<PlusOutlined />} onClick={() => openEditor(null)}>
              {t("skills.new")}
            </Button>
            <Button onClick={() => setImportOpen(true)}>{t("skills.import")}</Button>
            <Button aria-label={t("common.refresh")} icon={<ReloadOutlined />} onClick={() => { void load(); void members.refresh(); }}>
              {t("common.refresh")}
            </Button>
          </>
        }
      />
      <PageToolbar><OperationFilter filter={filter} /><Input allowClear aria-label={t("common.search")} placeholder={t("common.search")} value={search} onChange={(event) => setSearch(event.target.value)} /></PageToolbar>
      <ScopeBadge source={filter.source} value={filter.binding ?? t(filter.selection === "all" ? "scope.all" : "operation.none")} />
      <ReadState loading={loading} hasData={resource.hasData} error={resource.error} onRetry={() => void load()} />
      {filter.binding && <ReadState loading={members.loading} hasData={members.hasData} error={members.error} onRetry={() => void members.refresh()} />}
      <Spin spinning={loading}>
        <div className="skill-grid">
          {shownSkills.map((s) => (
            <Card
              key={s.id}
              size="small"
              className="hud skill-card"
              title={
                    <Space wrap>
                  <span>{s.name}</span>
                  {/* 照实显示版本号（legacy 技能为 v0）：与 CLI / REST 同一口径，回滚命令里的 --to 才对得上 */}
                  <Tag>{tr("skills.versionTag", { v: s.version ?? 0 })}</Tag>
                  <span className="mono dim">{s.id}</span>
                </Space>
              }
              extra={
                <Space size={4}>
                  <Button size="small" type="text" disabled={busyId === s.id} onClick={() => openEditor(s)}>{t("common.edit")}</Button>
                  <Button size="small" type="text" onClick={() => void exportSkill(s.id)}>{t("skills.export")}</Button>
                  <Tooltip title={t("skills.historyTip")}>
                    <Button
                      size="small"
                      type="text"
                      icon={<HistoryOutlined />}
                      aria-label={t("skills.historyTip")}
                      disabled={busyId === s.id}
                      onClick={() => void openHistory(s.id, s.name)}
                    />
                  </Tooltip>
                  <Popconfirm title={t("skills.deleteConfirm")} onConfirm={() => void remove(s.id)}>
                    <Button size="small" danger disabled={busyId === s.id}>
                      {t("common.delete")}
                    </Button>
                  </Popconfirm>
                </Space>
              }
            >
              {s.description && <div className="dim">{s.description}</div>}
              <div className="skill-line">
                {t("skills.triggerLabel")}
                {s.triggers.length ? (
                  s.triggers.map((tl) => (
                    <Tag key={tl}>{tl}</Tag>
                  ))
                ) : (
                  <span className="dim">—</span>
                )}
              </div>
              <div className="skill-line">
                 {t("skills.applyLabel")}{s.agents.length ? s.agents.map((a) => <Tag key={a}>{a}</Tag>) : <Tag color="purple">{t("skills.allAgents")}</Tag>}
              </div>
              <div className="skill-line">
                {t("skills.visibilityLabel")}
                {scopeTag(s)}
              </div>
              <div className="skill-line dim">
                {t("skills.usage", { used: s.useCount ?? 0, ok: s.successCount ?? 0 })}
                {s.source && s.source !== "manual" ? ` · ${s.source}` : ""}
              </div>
              <details className="skill-details"><summary>{t("skills.dependencies")}</summary>
                <div className="page-full-text">{[...(s.requiredTools ?? []), ...(s.dependencies ?? [])].join(" · ") || t("skills.dependenciesUnknown")}</div>
              </details>
              <details className="skill-details"><summary>{t("skills.f.instructions")}</summary><div className="skill-instructions">{s.instructions}</div></details>
            </Card>
          ))}
        </div>
        {!loading && !resource.error && filter.enabled && !members.loading && !members.error && (filter.selection === "all" || members.hasData) && shownSkills.length === 0 && (
          <BrandEmpty description={search.trim() || filter.selection !== "all" ? t("ux.noResults") : t("skills.empty")} className="pane-empty" />
        )}
      </Spin>

      <Card
        size="small"
        className="hud"
        style={{ marginTop: 16 }}
        title={
          <Space>
            <span>{t("skills.deletedCard")}</span>
            <Tag>{tr("skills.deletedCount", { n: resource.data ? deleted.length : "—" })}</Tag>
          </Space>
        }
      >
        {!resource.data && (resource.error || loading) ? <ReadState loading={loading} hasData={false} error={resource.error} onRetry={() => void load()} /> : deleted.length === 0 ? (
          <BrandEmpty description={t("skills.deletedEmpty")} />
        ) : (
          <Space orientation="vertical" size={8} style={{ width: "100%" }}>
            {deleted.map((d) => (
              <div key={d.id} className="skill-line">
                <Tag color="red">{t("skills.deletedBadge")}</Tag>
                <span className="mono">{d.id}</span>
                <span className="dim">
                  {d.deletedAt ? ` · ${d.deletedAt}` : ""}
                </span>
                <Button
                  size="small"
                  type="link"
                  icon={<HistoryOutlined />}
                  disabled={busyId === d.id}
                  onClick={() => void openHistory(d.id, d.id)}
                >
                  {t("skills.historyTip")}
                </Button>
              </div>
            ))}
          </Space>
        )}
      </Card>

      <Modal
        open={historyFor !== null}
        title={
          historyFor
            ? tr("skills.historyTitle", { name: historyFor.name })
            : t("skills.historyTip")
        }
        footer={null}
        width={760}
        onCancel={() => { ++historySequence.current; setHistoryFor(null); }}
        destroyOnHidden
      >
        <PageToolbar><Button aria-label={t("common.refresh")} disabled={historyLoading} onClick={() => { if (historyFor) void openHistory(historyFor.id, historyFor.name); }}>{t("common.refresh")}</Button></PageToolbar>
        <ReadState loading={historyLoading} hasData={historyHasSnapshot} error={historyError} onRetry={historyFor ? () => void openHistory(historyFor.id, historyFor.name) : undefined} />
        {history.length === 0 ? (
          historyHasSnapshot && !historyLoading && !historyError && <BrandEmpty description={t("skills.historyEmpty")} />
        ) : (
          <Table<SkillHistoryRow>
            size="small"
            rowKey="version"
            dataSource={history}
            pagination={false}
            columns={[
              {
                title: t("skills.colVersion"),
                dataIndex: "version",
                width: 110,
                render: (v: number) => (
                  <Space size={4}>
                    <Tag color={v === historyCurrent ? "blue" : "default"}>
                      {tr("skills.versionTag", { v })}
                    </Tag>
                    {v === historyCurrent && <Tag color="blue">{t("skills.currentVersion")}</Tag>}
                  </Space>
                ),
              },
              {
                title: t("skills.instructionsPreview"),
                key: "instructions",
                render: (_, r) => (
                  <Space orientation="vertical" size={0}>
                    <span>
                      <b>{r.name}</b>
                      {scopeTag(r)}
                      {r.description && <span className="dim"> · {r.description}</span>}
                    </span>
                    {/* 每版写了什么：名字各版相同，光看名字无从选回滚目标 */}
                    <span className="memory-body">{r.instructions.slice(0, 200)}</span>
                    <span className="dim">{[...(r.requiredTools ?? []), ...(r.dependencies ?? [])].join(" · ")}</span>
                  </Space>
                ),
              },
              {
                key: "ops",
                width: 160,
                render: (_, r) =>
                  r.version === historyCurrent ? null : (
                    <Popconfirm
                      title={tr("skills.rollbackConfirm", { to: r.version })}
                      onConfirm={() => rollback(historyFor?.id ?? "", r.version)}
                    >
                      <Button
                        size="small"
                        type="link"
                        icon={<ReloadOutlined />}
                        disabled={historyLoading || Boolean(historyError) || busyId === historyFor?.id}
                      >
                        {t("skills.rollbackTip")}
                      </Button>
                    </Popconfirm>
                  ),
              },
            ]}
          />
        )}
      </Modal>

      <Modal
        open={modal}
        title={editing ? t("skills.editTitle", { id: editing.id, v: editing.version ?? 0 }) : t("skills.new")}
        onCancel={() => { if (!saving) confirmDiscard(dirty, () => setModal(false)); }}
        onOk={() => void submit()}
        confirmLoading={saving}
        okText={t(editing ? "common.save" : "skills.create")}
        destroyOnHidden
      >
        <ScopeBadge source="instance">{t("scope.applicabilityHint")}</ScopeBadge>
        {editing && <div className="skill-line">{scopeTag(editing)}<span className="dim">{t("skills.editScopeHint")}</span></div>}
        <Form form={form} layout="vertical" disabled={saving} onFinish={() => void submit()} onValuesChange={() => setDirty(true)}>
          <Form.Item name="id" label="ID" rules={[{ required: true }, { pattern: /^[A-Za-z0-9_-]{1,48}$/, message: t("skills.idPattern") }]}>
            <Input disabled={Boolean(editing)} placeholder={t("skills.f.idPh")} />
          </Form.Item>
          <Form.Item name="name" label={t("skills.f.name")} rules={[{ required: true }]}>
            <Input placeholder={t("skills.f.namePh")} />
          </Form.Item>
          <Form.Item name="description" label={t("skills.f.desc")}>
            <Input />
          </Form.Item>
          <Form.Item name="triggers" label={t("skills.f.triggers")}>
            <Input placeholder="git push, git reset, git clean" />
          </Form.Item>
          <Form.Item name="agents" label={t("skills.f.agents")}>
            <Input disabled={editing?.visibility?.kind === "scoped"} placeholder="coding-agent, ops-agent" />
          </Form.Item>
          <Form.Item name="requiredTools" label={t("skills.f.requiredTools")}>
            <Input placeholder="read, terminal" />
          </Form.Item>
          <Form.Item name="dependencies" label={t("skills.f.dependencies")}>
            <Input placeholder="git, cargo" />
          </Form.Item>
          <Form.Item name="instructions" label={t("skills.f.instructions")} rules={[{ required: true }]}>
            <Input.TextArea rows={4} placeholder={t("skills.f.instructionsPh")} />
          </Form.Item>
        </Form>
      </Modal>

      <Modal open={importOpen} title={t("skills.import")} confirmLoading={importing}
        onOk={() => void importSkill()} okButtonProps={{ disabled: !importText.trim() }}
        onCancel={() => { if (!importing) confirmDiscard(importText.length > 0, () => setImportOpen(false)); }}>
        <p className="dim">{t("skills.transferHint")}</p>
        <Input.TextArea rows={16} aria-label={t("skills.import")} disabled={importing} value={importText}
          onChange={(event) => setImportText(event.target.value)} />
      </Modal>

      <Modal open={exportFor !== null} title={t("skills.exportTitle", { id: exportFor ?? "" })} footer={null} width={760}
        onCancel={() => { ++exportSequence.current; setExportFor(null); }}>
        <p className="dim">{t("skills.transferHint")}</p>
        <Spin spinning={exportLoading}><Input.TextArea rows={20} readOnly value={exportText} aria-label={t("skills.export")} /></Spin>
      </Modal>
    </div>
  );
}
