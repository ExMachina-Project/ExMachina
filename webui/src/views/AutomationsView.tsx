/** 自动化管理：定时任务（cron / 一次性）的创建、启停、手动执行与运行记录 */
import React, { useCallback, useEffect, useRef, useState } from "react";
import { Alert, Segmented, Collapse, Button, Drawer, Form, Input, Modal, Popconfirm, Select, Space, Spin, Switch, Table, Tag, message } from "antd";
import { BrandEmpty } from "../components/BrandEmpty";
import { CaretRightOutlined, PlusOutlined, ReloadOutlined } from "@ant-design/icons";
import { api, type CronJob, type CronRun } from "../api";
import { PageHeader } from "../components/PageHeader";
import { useExm } from "../store";
import { useT } from "../i18n/core";
import { operationContext, useOperationContext } from "../operationContext";
import { beginOperationTargetDraft, overrideOperationTargetDraft, resetOperationTargetDraft, type OperationTargetDraft } from "../operationTargetDraft";
import { confirmDiscard, useUnsavedChanges } from "../settingsNavigation";
import { PageToolbar, ReadState, ScopeBadge } from "../components/PageState";
import { OperationFilter, useOperationFilter } from "../components/OperationFilter";
import { useReadResource } from "../hooks/useReadResource";
import { useIsNarrow } from "../useIsNarrow";

/** 常用 cron 模板（4.4）：一键填入表达式 */
const CRON_TEMPLATES: { expr: string; labelKey: "cron.tpl.daily" | "cron.tpl.weekday" | "cron.tpl.hourly" | "cron.tpl.weekly" | "cron.tpl.monthly" }[] = [
  { expr: "0 9 * * *", labelKey: "cron.tpl.daily" },
  { expr: "0 9 * * 1-5", labelKey: "cron.tpl.weekday" },
  { expr: "0 * * * *", labelKey: "cron.tpl.hourly" },
  { expr: "0 9 * * 1", labelKey: "cron.tpl.weekly" },
  { expr: "0 9 1 * *", labelKey: "cron.tpl.monthly" },
];

export function AutomationsView(): React.ReactElement {
  const t = useT();
  const { groups } = useExm();
  const operationTarget = useOperationContext((state) => state.target);
  const requestNav = useExm((st) => st.requestNav);
  const [modal, setModal] = useState(false);
  const [saving, setSaving] = useState(false);
  const [runsFor, setRunsFor] = useState<CronJob | null>(null);
  const runsJob = useRef<string | null>(null);
  const [runs, setRuns] = useState<CronRun[]>([]);
  const [runsHasSnapshot, setRunsHasSnapshot] = useState(false);
  const [targetDraft, setTargetDraft] = useState<OperationTargetDraft>(() => beginOperationTargetDraft(null));
  const [formEdited, setFormEdited] = useState(false);
  const [form] = Form.useForm();
  const [search, setSearch] = useState("");
  const [runsError, setRunsError] = useState<string | null>(null);
  const [runsLoading, setRunsLoading] = useState(false);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [runBusyId, setRunBusyId] = useState<string | null>(null);
  const runPending = useRef<string | null>(null);
  const [runResult, setRunResult] = useState<{ id: string; status?: string; session?: string; detail: string } | null>(null);
  const filter = useOperationFilter();
  const narrow = useIsNarrow();
  const runsSequence = useRef(0);
  const submitPending = useRef(false);
  const resource = useReadResource(`cron:${filter.queryKey}`, () => api.listCron(filter.binding), filter.enabled);
  // 通知通道是实例目录；筛选执行对象既不重读此目录，也不重置表单所选通道。
  const channelCatalog = useReadResource("cron:channels", api.listChannels);
  const jobs = resource.data ?? [];
  const channels = channelCatalog.data ?? [];
  const { loading, error, refresh: load } = resource;
  const draftGroup = targetDraft.target?.kind === "group" ? targetDraft.target.id : "";
  const sessionCandidates = useReadResource(`cron-draft:${JSON.stringify([targetDraft.target?.kind ?? null, targetDraft.target?.id ?? null])}`,
    () => api.listAllSessions(draftGroup), modal && Boolean(draftGroup));
  const sessions = sessionCandidates.data ?? [];
  useUnsavedChanges(modal && formEdited);

  const currentDefaultTarget = useCallback(() => {
    const current = operationContext.getState();
    return current.status === "ready" && current.target?.kind === "group" && current.directory.some((item) => item.kind === "group" && item.id === current.target!.id)
      ? current.target : null;
  }, []);

  const openCreate = () => {
    form.resetFields();
    const nextDraft = beginOperationTargetDraft(currentDefaultTarget());
    setTargetDraft(nextDraft);
    setFormEdited(false);
    form.setFieldsValue({ group: nextDraft.target?.kind === "group" ? nextDraft.target.id : undefined });
    setModal(true);
  };

  const cancelCreate = () => { if (!saving) confirmDiscard(formEdited, () => {
    setModal(false);
    setFormEdited(false);
    form.resetFields();
  }); };

  const resetTargetToDefault = () => confirmDiscard(formEdited, () => {
    const nextDraft = resetOperationTargetDraft(targetDraft, currentDefaultTarget());
    setTargetDraft(nextDraft);
    setFormEdited(true);
    form.setFieldsValue({ group: nextDraft.target?.kind === "group" ? nextDraft.target.id : undefined, targetSession: undefined });
  });

  useEffect(() => () => { ++runsSequence.current; }, []);

  const submit = async () => {
    if (submitPending.current) return;
    submitPending.current = true;
    let v;
    try { v = await form.validateFields(); } catch { submitPending.current = false; return; }
    setSaving(true);
    try {
      const mode = (v.mode ?? "cron") as string;
      const oneOff = mode === "at";
      const queue = mode === "queue";
      if (!v.group || !groups.some((group) => group.id === v.group)) throw new Error(t("cron.groupOnly"));
      if (oneOff && v.targetSession) {
        const fixed = await api.getSession(v.targetSession);
        if (fixed.groupId !== v.group) throw new Error(t("operation.scopeMismatch"));
      }
      await api.createCron({
        name: v.name,
        prompt: v.prompt,
        kind: mode,
        cron: oneOff || queue ? undefined : (v.cron as string | undefined),
        at: oneOff ? (v.at as string | undefined) : undefined,
        // 连续任务：按序执行的任务 id 列表（后端要求至少一项）
        steps: queue
          ? ((v.steps ?? []) as string[]).map((s) => s.trim()).filter(Boolean)
          : undefined,
        // 一次性任务可投递到已有会话；留空则按 sessionTitle 新建/复用
        targetSession: oneOff ? (v.targetSession || undefined) : undefined,
        group: v.group || undefined,
        sessionTitle: v.sessionTitle || undefined,
        notifyChannels: ((v.notifyChannels ?? []) as string[]).map((s) => s.trim()).filter(Boolean),
      });
      message.success(t("cron.created"));
      setModal(false);
      setFormEdited(false);
      form.resetFields();
      await load();
    } catch (e) {
      message.error(t("cron.createFailed", { err: String(e) }));
    } finally {
      submitPending.current = false;
      setSaving(false);
    }
  };

  const toggle = async (job: CronJob, enabled: boolean) => {
    setBusyId(job.id);
    try { await api.updateCron(job.id, { enabled }); await load(); }
    catch (failure) { message.error(String(failure)); }
    finally { setBusyId(null); }
  };

  const runNow = async (job: CronJob) => {
    if (runPending.current) return;
    runPending.current = job.id; setRunBusyId(job.id);
    try {
      const run = await api.runCron(job.id);
      setRunResult({ id: job.id, status: run.status, session: run.sessionId, detail: run.summary });
    } catch (e) {
      setRunResult({ id: job.id, detail: t("cron.runUnconfirmed", { job: job.id, err: String(e) }) });
    } finally { runPending.current = null; setRunBusyId(null); }
  };

  const openRuns = async (job: CronJob) => {
    const request = ++runsSequence.current;
    setRunsFor(job);
    if (runsJob.current !== job.id) { setRuns([]); setRunsHasSnapshot(false); }
    runsJob.current = job.id;
    setRunsError(null); setRunsLoading(true);
    try {
      const next = await api.cronRuns(job.id, 30);
      if (request === runsSequence.current) { setRuns(next); setRunsHasSnapshot(true); }
    }
    catch (failure) { if (request === runsSequence.current) setRunsError(String(failure)); }
    finally { if (request === runsSequence.current) setRunsLoading(false); }
  };

  return (
    <div className="pane-wrap scope-managed-page automations-pane">
      <PageHeader
        en="CRON"
        title={t("nav.cron")}
        desc={t("cron.desc")}
        scope={<ScopeBadge source={filter.source} value={filter.binding ?? t(filter.enabled ? "scope.all" : "operation.none")} />}
        actions={
          <>
            <Button aria-label={t("cron.new")} type="primary" icon={<PlusOutlined />} onClick={openCreate}>
              {t("cron.new")}
            </Button>
            <Button aria-label={t("common.refresh")} icon={<ReloadOutlined />} onClick={() => { void load(); void channelCatalog.refresh(); }}>
              {t("common.refresh")}
            </Button>
          </>
        }
      />
      <PageToolbar><OperationFilter filter={filter} /><Input allowClear aria-label={t("common.search")} placeholder={t("common.search")} value={search} onChange={(event) => setSearch(event.target.value)} /></PageToolbar>
      <ReadState loading={loading} hasData={resource.hasData} error={error} onRetry={() => void load()} />
      {runResult && <Alert className="cron-run-result" showIcon
        type={runResult.status === "done" ? "success" : runResult.status === "failed" || !runResult.status ? "error" : "info"}
        title={runResult.status ? t("cron.runResult", { job: runResult.id, status: runResult.status, session: runResult.session ?? "" }) : runResult.detail}
        description={runResult.status ? <div className="page-full-text">{runResult.detail}</div> : undefined} />}
      <Spin spinning={loading}>
        <Table<CronJob>
          size="small"
          rowKey="id"
          pagination={{ pageSize: 20, hideOnSinglePage: true }}
          scroll={{ x: 780 }}
          dataSource={jobs.filter((job) => `${job.name} ${job.id} ${job.group ?? ""}`.toLocaleLowerCase().includes(search.trim().toLocaleLowerCase()))}
          locale={{ emptyText: !filter.enabled ? filter.error ?? t("operation.loading") : error ? t("read.failed") : loading ? t("read.loading")
            : <BrandEmpty description={t(search.trim() || filter.selection !== "all" ? "ux.noResults" : "cron.empty")} /> }}
          columns={[
            {
              title: t("cron.colJob"),
              render: (_, j) => (
                <Space orientation="vertical" size={0}>
                  <b>{j.name}</b>
                  <span className="mono dim">{j.id}</span>
                </Space>
              ),
            },
            {
              title: t("cron.colSchedule"),
              render: (_, j) => {
                // 任务类型（v0.4.0 三类型）：缺省按 cron/at 有无推断，与后端 job_kind 同口径
                const kind = j.kind ?? (j.cron ? "cron" : "at");
                return (
                  <Space orientation="vertical" size={2}>
                    {kind === "queue" ? (
                      <Tag>{t("cron.kind.queue")}</Tag>
                    ) : kind === "at" ? (
                      <Tag>{t("cron.oneOff", { at: j.at ?? "" })}</Tag>
                    ) : (
                      <Tag>cron[{j.cron ?? ""}]</Tag>
                    )}
                    {kind === "queue" && j.steps && j.steps.length > 0 && (
                      <span className="mono dim">
                        {t("cron.f.stepsShort")}: {j.steps.join(" → ")}
                      </span>
                    )}
                    {kind === "at" && j.targetSession && (
                      <span className="mono dim">
                        → {j.targetSession.slice(0, 8)}…
                      </span>
                    )}
                    {j.enabled && j.nextRunAt && (
                      <span className="dim mono">{t("cron.nextRun", { at: new Date(j.nextRunAt).toLocaleString() })}</span>
                    )}
                  </Space>
                );
              },
            },
            {
              title: t("cron.colGroup"),
              render: (_, j) => (
                <Space orientation="vertical" size={0}>
                  <span className="mono">{j.group ?? t("cron.currentGroup")}</span>
                  {j.notifyChannels && j.notifyChannels.length > 0 && (
                    <span className="mono dim">
                      {t("cron.f.notifyChannels")}: {j.notifyChannels.join(", ")}
                    </span>
                  )}
                </Space>
              ),
            },
            {
              title: t("cron.colEnabled"),
              render: (_, j) => <Switch size="small" aria-label={`${t("cron.colEnabled")} · ${j.name}`} loading={busyId === j.id} checked={j.enabled} onChange={(v) => void toggle(j, v)} />,
            },
            {
              title: t("cron.colLastRun"),
              render: (_, j) => (
                <span className="mono dim">
                  {j.lastRunAt ?? t("cron.notRun")}
                  {j.lastStatus ? ` · ${j.lastStatus}` : ""}
                </span>
              ),
            },
            {
              title: t("cron.colOps"),
              render: (_, j) => (
                <Space>
                  <Button aria-label={t("cron.run")} size="small" icon={<CaretRightOutlined />} loading={runBusyId === j.id} disabled={Boolean(runBusyId && runBusyId !== j.id)} onClick={() => void runNow(j)}>
                    {t("cron.run")}
                  </Button>
                  <Button size="small" onClick={() => void openRuns(j)}>
                    {t("cron.runs")}
                  </Button>
                  <Popconfirm title={t("cron.deleteConfirm")} description={j.id} onConfirm={() => api.deleteCron(j.id).then(load).catch((failure) => message.error(String(failure)))}>
                    <Button size="small" danger>
                      {t("common.delete")}
                    </Button>
                  </Popconfirm>
                </Space>
              ),
            },
          ]}
        />
      </Spin>

      <Drawer title={t("cron.runsTitle", { name: runsFor?.name ?? "" })} open={runsFor !== null} onClose={() => { ++runsSequence.current; setRunsFor(null); }} size={narrow ? "100%" : 520}>
        <ScopeBadge source="bound" value={runsFor ? `${runsFor.id} · ${runsFor.group ?? ""}` : null} />
        <ReadState loading={runsLoading} hasData={runsHasSnapshot} error={runsError} onRetry={runsFor ? () => void openRuns(runsFor) : undefined} />
        {runsHasSnapshot && !runsLoading && !runsError && runs.length === 0 && <BrandEmpty description={t("cron.noRuns")} />}
        {runs.map((r) => (
          <div key={r.id} className="run-row">
            <div>
              <Tag color={r.status === "done" ? "success" : "error"}>{r.status}</Tag>
              <span className="mono dim">{r.startedAt}</span>
            </div>
            <div className="dim page-full-text">
              {t("cron.sessionLabel")}{" "}
              <button
                className="link-btn mono dim"
                title={t("tasks.pickOne")}
                onClick={() => requestNav("chat", r.sessionId)}
              >
                {r.sessionId.slice(0, 8)}
              </button>{" "}
              · {r.summary}
            </div>
          </div>
        ))}
      </Drawer>

      <Modal
        open={modal}
        title={t("cron.modalNew")}
        onCancel={cancelCreate}
        onOk={() => void submit()}
        confirmLoading={saving}
        okText={t("cron.create")}
        destroyOnHidden
      >
        <Form form={form} layout="vertical" disabled={saving} onFinish={() => void submit()} initialValues={{ mode: "cron" }} onValuesChange={(changed) => {
          if (Object.prototype.hasOwnProperty.call(changed, "group")) {
            const group = groups.find((item) => item.id === changed.group);
            setTargetDraft((draft) => overrideOperationTargetDraft(draft, group ? { kind: "group", id: group.id, name: group.name } : null));
            form.setFieldsValue({ targetSession: undefined });
          }
          setFormEdited(true);
        }}>
          <Form.Item name="name" label={t("cron.f.name")} rules={[{ required: true }]}>
            <Input placeholder={t("cron.f.namePh")} />
          </Form.Item>
          <Form.Item name="prompt" label={t("cron.f.prompt")} rules={[{ required: true }]}>
            <Input.TextArea rows={3} placeholder={t("cron.f.promptPh")} />
          </Form.Item>
          <Form.Item name="mode" label={t("cron.f.mode")}>
            <Segmented
              options={[
                { value: "cron", label: t("cron.mode.cron") },
                { value: "at", label: t("cron.mode.at") },
                { value: "queue", label: t("cron.mode.queue") },
              ]}
            />
          </Form.Item>
          <Form.Item noStyle shouldUpdate={(a, b) => a.mode !== b.mode}>
            {({ getFieldValue }) =>
              getFieldValue("mode") === "at" ? (
                <>
                  <Form.Item name="at" label={t("cron.f.at")} rules={[{ required: true }]}>
                    <Input placeholder="2030-01-01T09:00:00Z" />
                  </Form.Item>
                  <Form.Item name="targetSession" label={t("cron.f.targetSession")} extra={t("cron.f.targetSessionExtra")}>
                    <Select
                      allowClear
                      showSearch
                      optionFilterProp="label"
                      loading={sessionCandidates.loading}
                      placeholder={t("cron.f.targetSessionPh")}
                      options={sessions.map((s) => ({ value: s.id, label: `${s.title}（${s.id.slice(0, 8)}…）` }))}
                    />
                  </Form.Item>
                </>
              ) : getFieldValue("mode") === "queue" ? (
                /* 连续任务：按序执行的步骤任务 id（后端要求至少一项） */
                <Form.Item
                  name="steps"
                  label={t("cron.f.steps")}
                  extra={t("cron.f.stepsExtra")}
                  rules={[
                    {
                      validator: (_, value: string[]) =>
                        Array.isArray(value) && value.map((s) => s.trim()).filter(Boolean).length > 0
                          ? Promise.resolve()
                          : Promise.reject(new Error(t("cron.f.stepsRequired"))),
                    },
                  ]}
                >
                  <Select
                    mode="tags"
                    allowClear
                    placeholder={t("cron.f.stepsPh")}
                    tokenSeparators={[",", " ", "\n"]}
                  />
                </Form.Item>
              ) : (
                <>
                  <Form.Item label={t("cron.templates")} style={{ marginBottom: 6 }}>
                    <Space size={4} wrap>
                      {CRON_TEMPLATES.map((tpl) => (
                        <Button
                          key={tpl.expr}
                          size="small"
                           onClick={() => { form.setFieldsValue({ cron: tpl.expr }); setFormEdited(true); }}
                          title={tpl.expr}
                        >
                          {t(tpl.labelKey)}
                        </Button>
                      ))}
                    </Space>
                  </Form.Item>
                  <Form.Item
                    name="cron"
                    label={t("cron.f.cron")}
                    rules={[{ required: true }, { pattern: /^(\S+\s+){4}\S+$/, message: t("cron.cronPattern") }]}
                  >
                    <Input placeholder="0 9 * * *" />
                  </Form.Item>
                </>
              )
            }
          </Form.Item>
          <Form.Item name="group" label={t("cron.f.group")} rules={[{ required: true, message: t("cron.groupOnly") }]}>
            <Select
              allowClear
              placeholder={t("cron.f.groupPh")}
              options={groups.map((g) => ({ value: g.id, label: `${g.name}（${g.id}）` }))}
            />
          </Form.Item>
          {operationTarget?.kind === "single" && !draftGroup && <Alert type="warning" showIcon title={t("cron.groupOnly")} />}
          <ReadState loading={sessionCandidates.loading} hasData={sessionCandidates.hasData} error={sessionCandidates.error} onRetry={() => void sessionCandidates.refresh()} />
          <div className="settings-context-note" role="status" aria-live="polite">
            <span>
              {targetDraft.source === "default" ? "默认对象快照" : "手动覆盖"}
              {targetDraft.target ? ` · ${targetDraft.target.kind === "group" ? t("operation.group") : t("operation.single")} ${targetDraft.target.name}（${targetDraft.target.id}）` : " · 未选择执行组"}
              {operationTarget && targetDraft.source === "default" && (operationTarget.kind !== targetDraft.target?.kind || operationTarget.id !== targetDraft.target?.id) ? " · 侧栏默认已变化；此草稿保持原目标" : ""}
            </span>
            <Button size="small" type="link" onClick={resetTargetToDefault}>重置为当前默认</Button>
          </div>

          <Collapse
            ghost
            className="form-advanced"
            items={[
              {
                key: "adv",
                label: t("cron.adv"),
                children: (
                  <>
                    <Form.Item
                      name="sessionTitle"
                      label={t("cron.f.sessionTitle")}
                      extra={t("cron.f.sessionTitleExtra")}
                    >
                      <Input placeholder={t("cron.f.sessionTitlePh")} />
                    </Form.Item>
                    <Form.Item
                      name="notifyChannels"
                      label={t("cron.f.notifyChannels")}
                      extra={t("cron.f.notifyChannelsExtra")}
                    >
                      <Select
                        mode="multiple"
                        allowClear
                        loading={channelCatalog.loading}
                        placeholder={t("cron.f.notifyChannelsPh")}
                        options={channels.map((c) => ({
                          value: c.id,
                          label: c.account ? `${c.account}（${c.id}）` : c.id,
                        }))}
                      />
                    </Form.Item>
                    <ReadState loading={channelCatalog.loading} hasData={channelCatalog.hasData} error={channelCatalog.error} onRetry={() => void channelCatalog.refresh()} />
                  </>
                ),
              },
            ]}
          />
        </Form>
      </Modal>
    </div>
  );
}
