/** 技能包管理：派发时按触发词自动携带的指令包（数据化技能，热装载） */
import React, { useRef, useState } from "react";
import {
  Button,
  Card,
  Form,
  Input,
  Modal,
  Pagination,
  Popconfirm,
  Space,
  Spin,
  Tag,
  Tooltip,
  message,
} from "antd";
import { BrandEmpty } from "../components/BrandEmpty";
import { HistoryOutlined, PlusOutlined, ReloadOutlined } from "@ant-design/icons";
import {
  api,
  type SkillDef,
} from "../api";
import { PageHeader } from "../components/PageHeader";
import { tr, useT } from "../i18n/core";
import { ReadState, ScopeBadge, PageToolbar } from "../components/PageState";
import { OperationFilter, useOperationFilter } from "../components/OperationFilter";
import { useReadResource } from "../hooks/useReadResource";
import { confirmDiscard, useUnsavedChanges } from "../settingsNavigation";

const HISTORY_PAGE_SIZE = 10;

function SkillDependencies({ requiredTools = [], dependencies = [] }: Pick<SkillDef, "requiredTools" | "dependencies">) {
  const t = useT();
  return <details className="skill-details">
    <summary>{t("skills.dependencies")}</summary>
    {requiredTools.length > 0 && <div><b>{t("skills.toolsLabel")}</b> {requiredTools.join(" · ")}</div>}
    {dependencies.length > 0 && <div><b>{t("skills.runtimeLabel")}</b> {dependencies.join(" · ")}</div>}
    {!requiredTools.length && !dependencies.length && <div className="dim">{t("skills.dependenciesUnknown")}</div>}
  </details>;
}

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
  const [historyPage, setHistoryPage] = useState(1);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [search, setSearch] = useState("");
  const [dirty, setDirty] = useState(false);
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
  const members = useReadResource(`skill-applicability:${filter.queryKey}`, async () => {
    const roster = await api.agents(filter.binding ?? "");
    const single = filter.chosen?.kind === "single" ? filter.chosen.id : null;
    if (!Array.isArray(roster) || roster.some((member) => !member?.identifier?.trim())
      || (single !== null && (roster.length !== 1 || roster[0].identifier !== single))) {
      throw new Error(t("skills.invalidRoster"));
    }
    return new Set(roster.map((member) => member.identifier));
  }, filter.enabled && Boolean(filter.binding));
  const keyword = search.trim().toLocaleLowerCase();
  const shownSkills = skills.filter((skill) => {
    // 空组没有可命中的成员。侧栏 ID 也不能替代服务端实际回读的成员。
    if (filter.selection !== "all" && (!members.data?.size || (skill.agents.length && !skill.agents.some((id) => members.data?.has(id))))) return false;
    return !keyword || [skill.name, skill.id, skill.description, ...skill.triggers, ...skill.agents,
      ...(skill.requiredTools ?? []), ...(skill.dependencies ?? [])].some((value) => value.toLocaleLowerCase().includes(keyword));
  });

  const versions = useReadResource(historyFor?.id ?? "", async () => {
    if (!historyFor) throw new Error(t("skills.invalidHistory"));
    const snapshot = await api.skillVersions(historyFor.id);
    if (snapshot.id !== historyFor.id || !Array.isArray(snapshot.versions)) throw new Error(t("skills.invalidHistory"));
    return snapshot;
  }, Boolean(historyFor));
  const history = versions.data?.versions ?? [];
  const page = Math.min(historyPage, Math.max(1, Math.ceil(history.length / HISTORY_PAGE_SIZE)));
  const pageEnd = history.length - (page - 1) * HISTORY_PAGE_SIZE;
  const openHistory = (id: string, name: string) => {
    setHistoryPage(1);
    setHistoryFor({ id, name });
  };

  const rollback = async (to: number) => {
    if (mutation.current || !historyFor || !versions.data || versions.loading || versions.error) return;
    mutation.current = true;
    const { id } = historyFor;
    setBusyId(id);
    try {
      const r = await api.rollbackSkill(id, to);
      if (r.id !== id || r.rolledBackTo !== to) throw new Error(t("skills.invalidHistory"));
      message.success(tr("skills.rollbackDone", { to, v: r.version }));
    } catch (e) {
      message.error(tr("common.opFailed", { err: String(e) }));
    } finally {
      // 写回执与重新读取分离。即使回执丢失也只重读，读失败保留上次版本并禁用回滚。
      await Promise.all([versions.refresh(), load()]);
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
      <PageToolbar>
        <OperationFilter filter={filter} />
        <Input allowClear aria-label={t("common.search")} placeholder={t("skills.searchHint")} value={search} onChange={(event) => setSearch(event.target.value)} />
      </PageToolbar>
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
                <Space size={4} wrap>
                  <Button size="small" type="text" disabled={busyId === s.id} onClick={() => openEditor(s)}>{t("common.edit")}</Button>
                  <Button size="small" type="text" onClick={() => void exportSkill(s.id)}>{t("skills.export")}</Button>
                  <Tooltip title={t("skills.historyTip")}>
                    <Button
                      size="small"
                      type="text"
                      icon={<HistoryOutlined />}
                      aria-label={t("skills.historyTip")}
                      disabled={busyId === s.id}
                      onClick={() => openHistory(s.id, s.name)}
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
              <SkillDependencies requiredTools={s.requiredTools} dependencies={s.dependencies} />
              <details className="skill-details"><summary>{t("skills.f.instructions")}</summary><div className="skill-instructions">{s.instructions}</div></details>
            </Card>
          ))}
        </div>
        {!loading && !resource.error && filter.enabled && !members.loading && !members.error && (filter.selection === "all" || members.hasData) && shownSkills.length === 0 && (
          <BrandEmpty description={!skills.length ? t("skills.empty") : filter.selection !== "all" && !members.data?.size
            ? t("skills.noMembers") : keyword ? t("ux.noResults") : t("skills.noApplicable")} className="pane-empty" />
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
                  onClick={() => openHistory(d.id, d.id)}
                >
                  {t("skills.historyTip")}
                </Button>
              </div>
            ))}
          </Space>
        )}
      </Card>

      <Modal
        className="skill-history"
        open={historyFor !== null}
        title={historyFor ? t("skills.historyTitle", { name: historyFor.name }) : t("skills.historyTip")}
        footer={null}
        width={760}
        onCancel={() => setHistoryFor(null)}
        destroyOnHidden
      >
        <PageToolbar>
          <Button aria-label={t("common.refresh")} disabled={versions.loading || busyId === historyFor?.id}
            onClick={() => void versions.refresh()}>{t("common.refresh")}</Button>
          {versions.data?.deleted && <Tag color="red">{t("skills.deletedBadge")}</Tag>}
          <span className="mono dim">{historyFor?.id}</span>
          <Pagination size="small" simple={{ readOnly: true }} hideOnSinglePage showSizeChanger={false}
            current={page} pageSize={HISTORY_PAGE_SIZE} total={history.length} onChange={setHistoryPage} />
        </PageToolbar>
        <ReadState loading={versions.loading} hasData={versions.hasData} error={versions.error} onRetry={() => void versions.refresh()} />
        {versions.hasData && !versions.loading && !versions.error && !history.length && <BrandEmpty description={t("skills.historyEmpty")} />}
        {history.slice(Math.max(0, pageEnd - HISTORY_PAGE_SIZE), pageEnd).reverse().map((row) => (
          <article key={row.version} className="skill-history-row">
            <div className="skill-history-header">
              <Tag color={row.version === versions.data?.current ? "blue" : "default"}>{t("skills.versionTag", { v: row.version })}</Tag>
              <b>{row.name}</b>
              {scopeTag(row)}
              {row.version === versions.data?.current ? <Tag color="blue">{t("skills.currentVersion")}</Tag> : (
                <Popconfirm title={t("skills.rollbackConfirm", { to: row.version })} onConfirm={() => rollback(row.version)}>
                  <Button size="small" type="link" icon={<ReloadOutlined />}
                    disabled={versions.loading || Boolean(versions.error) || busyId !== null}>
                    {t("skills.rollbackTip")}
                  </Button>
                </Popconfirm>
              )}
            </div>
            {row.description && <div className="dim">{row.description}</div>}
            <div>{t("skills.applyLabel")}{row.agents?.length ? row.agents.join(" · ") : t("skills.allAgents")}</div>
            {row.triggers?.length > 0 && <div>{t("skills.triggerLabel")}{row.triggers.join(" · ")}</div>}
            <SkillDependencies requiredTools={row.requiredTools} dependencies={row.dependencies} />
            <details className="skill-details">
              <summary>{t("skills.fullInstructions")}</summary>
              <div className="skill-instructions">{row.instructions}</div>
            </details>
          </article>
        ))}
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
