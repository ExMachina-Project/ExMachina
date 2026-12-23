/** 专用 Legacy 归属计划/确认：只在用户点击时请求，不轮询、不从邻域或侧栏猜项目。 */
import React, { useEffect, useRef, useState } from "react";
import { Alert, Button, Checkbox, Input, List, Modal, Space } from "antd";
import { memoryForTarget, validateMemoryGraphScopeRepairInput, type MemoryGraphScopeRepairPrepared,
  type MemoryGraphScopeRepairCommitted } from "../../api/memory";
import { confirmDiscard, useUnsavedChanges } from "../../settingsNavigation";
import { useT } from "../../i18n/core";
import { useOperationContext } from "../../operationState";

// 新键由共享 i18n owner 集成；在此之前明确使用一致中文回退，不展示未翻译键名。
const fallback = {
  title: "旧项目归属修复", open: "手工计划 Legacy 归属修复", workspace: "明确批准的项目根",
  workspaceHelp: "手工输入网关机器上已批准的绝对规范目录；不继承侧栏、当前目录或管理登录的项目授权。",
  approveProject: "我明确批准将下列完整目标映射到此项目；不会按图连通性推断其他来源同属此项目。",
  targets: "完整目标与版本 JSON", targetsHelp: "手工粘贴 expectedRevision 和完整 targets（每条 id/expectedRevision，最多 256 条）。隔离的旧来源不能从普通项目邻域自动选取，缺引用闭包会被拒绝。",
  plan: "生成新的只读计划", fullPlan: "完整计划（原样核对/复制）", targetApprovals: "本次明确批准的全部目标/记录版本",
  sourceApprovals: "逐项核对每个来源到同一项目", confirmAll: "我已核对全部目标、全部来源及其版本，并明确确认它们都属于上述同一项目。",
  typeProject: "再次输入完全相同的项目根以确认", confirm: "明确确认归属修复",
  boundary: "仅修复旧 project 缺少项目身份的记录；保留正文、其他归属轴、冻结学习来源及旧版本。跨文件提交不是事务，未知时保留屏障，不自动恢复或重放。",
  draftKept: "草稿和完整计划已保留；禁止自动重放。提交失败后即使重新取得相同计划也不能再次提交。",
  scopeChanged: "管理范围、能力或来源状态已变化：草稿保留，旧计划禁止提交。恢复原范围后仍须显式生成并重新核对新计划。",
  missingCapability: "当前未声明独立归属修复能力；普通可编辑权限不能代替 repair owner。",
  completed: "归属修复已确认提交；以下回执仅属于冻结的原对象/项目，不可重放。",
  deliveryUnknown: "确认期间原范围、能力或来源版本已变化：动作可能已提交，但迟到回执未附入当前视图。保留原草稿，先核验，不重放。",
  rebind: "已恢复原对象；仅解除范围锁以重新计划（不重放旧确认）",
} as const;

export function MemoryGraphScopeRepairPanel({ target, available, sourceVersion, onCommitted }: {
  target: string; available: boolean; sourceVersion: number; onCommitted: () => void;
}) {
  const t = useT(); const [frozenTarget, setFrozenTarget] = useState<string>();
  const browsingTarget = useOperationContext((state) => state.target);
  const browsingStatus = useOperationContext((state) => state.status);
  const browsingRevision = useOperationContext((state) => state.revision);
  const browsingBinding = browsingTarget ? browsingTarget.kind === "single" ? `single:${browsingTarget.id}` : browsingTarget.id : null;
  // 上层 MemoryWorkspace 会保留旧草稿范围；侧栏改变也不能让已打开的修复继续提交。
  const [browsingAtOpen, setBrowsingAtOpen] = useState<{ binding: string | null; revision: number }>();
  const contextUnchanged = browsingAtOpen === undefined || (browsingBinding === browsingAtOpen.binding
    && browsingRevision === browsingAtOpen.revision && browsingStatus === "ready");
  const canRebind = Boolean(frozenTarget && !contextUnchanged && target === frozenTarget && available
    && browsingBinding === frozenTarget && browsingStatus === "ready");
  const label = (key: keyof typeof fallback) => { const name = `memoryGraph.scopeRepair.${key}`; const value = t(name); return value === name ? fallback[key] : value; };
  return <section aria-label={label("title")}>
    <Button disabled={!available || Boolean(frozenTarget)} onClick={() => { setBrowsingAtOpen({ binding: browsingBinding, revision: browsingRevision }); setFrozenTarget(target); }}>{label("open")}</Button>
    {!available && !frozenTarget && <p className="pane-hint">{label("missingCapability")}</p>}
    {frozenTarget && <RepairWorkspace frozenTarget={frozenTarget} currentTarget={target} available={available && contextUnchanged}
      sourceVersion={sourceVersion} scopeRevision={browsingRevision} canRebind={canRebind}
      onRebind={() => { if (canRebind) setBrowsingAtOpen({ binding: browsingBinding, revision: browsingRevision }); }}
      onClose={() => { setFrozenTarget(undefined); setBrowsingAtOpen(undefined); }} onCommitted={onCommitted} />}
  </section>;
}

function RepairWorkspace({ frozenTarget, currentTarget, available, sourceVersion, scopeRevision, canRebind, onRebind, onClose, onCommitted }: {
  frozenTarget: string; currentTarget: string; available: boolean; sourceVersion: number; scopeRevision: number;
  canRebind: boolean; onRebind: () => void; onClose: () => void; onCommitted: () => void;
}) {
  const t = useT();
  const label = (key: keyof typeof fallback) => { const name = `memoryGraph.scopeRepair.${key}`; const value = t(name); return value === name ? fallback[key] : value; };
  const [workspace, setWorkspace] = useState(""); const [draft, setDraft] = useState("");
  const [projectApproved, setProjectApproved] = useState(false); const [typedProject, setTypedProject] = useState("");
  const [prepared, setPrepared] = useState<{ value: MemoryGraphScopeRepairPrepared; workspace: string; draft: string; sourceVersion: number; scopeGeneration: number }>();
  const [checkedSources, setCheckedSources] = useState<string[]>([]); const [confirmed, setConfirmed] = useState(false);
  const [invalidated, setInvalidated] = useState(false); const [pending, setPending] = useState(false);
  const [error, setError] = useState<string>(); const [receipt, setReceipt] = useState<MemoryGraphScopeRepairCommitted>();
  // 仅限本 RepairWorkspace 生命周期的一次性闩；不是摘要缓存，更不替代服务端耐久屏障。
  const [attempted, setAttempted] = useState(false); const attemptStarted = useRef(false);
  const lock = useRef(false); const mounted = useRef(true);
  const current = useRef({ target: currentTarget, available, sourceVersion, revision: scopeRevision, generation: 0 });
  if (current.current.target !== currentTarget || current.current.available !== available || current.current.sourceVersion !== sourceVersion
    || current.current.revision !== scopeRevision) {
    current.current = { target: currentTarget, available, sourceVersion, revision: scopeRevision, generation: current.current.generation + 1 };
  }
  // 撤下后恢复同一值也属新代际；异步结果不能只比较最终相等的布尔能力/对象/版本。
  const scopeGeneration = current.current.generation; const initialGeneration = useRef(scopeGeneration);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  useEffect(() => {
    if (currentTarget !== frozenTarget || !available || scopeGeneration !== initialGeneration.current) {
      setInvalidated(true); setConfirmed(false); setCheckedSources([]); setTypedProject("");
    }
  }, [currentTarget, frozenTarget, available, scopeGeneration]);
  useUnsavedChanges(Boolean(draft || workspace || prepared), pending);
  const resetApproval = () => { setInvalidated(true); setConfirmed(false); setCheckedSources([]); setTypedProject(""); };
  const rebind = () => {
    if (lock.current || attemptStarted.current || !canRebind) return;
    resetApproval(); onRebind();
  };
  const inputsLocked = pending || attempted;
  const scopeValid = currentTarget === frozenTarget && available;
  const inputUnchanged = Boolean(prepared && prepared.workspace === workspace && prepared.draft === draft && prepared.sourceVersion === sourceVersion
    && prepared.scopeGeneration === scopeGeneration);
  const sourceKey = (id: string, version: number) => JSON.stringify([id, version]);
  const sources = prepared?.value.plan.sourceVersions ?? [];
  const allSources = sources.length > 0 && sources.every((source) => checkedSources.includes(sourceKey(source.id, source.expectedVersion)));
  const canConfirm = scopeValid && inputUnchanged && !invalidated && !pending && !attempted && !receipt
    && projectApproved && allSources && confirmed && typedProject === workspace && !attemptStarted.current;
  const plan = async () => {
    if (lock.current || attemptStarted.current || !projectApproved || !scopeValid || !workspace || !draft) return;
    const frozen = { workspace, draft, sourceVersion, scopeGeneration };
    lock.current = true; setPending(true); setError(undefined); setConfirmed(false); setCheckedSources([]); setTypedProject("");
    try {
      if (new TextEncoder().encode(frozen.draft).byteLength > 256 * 1024) throw new Error(t("memoryGraph.invalidResponse"));
      const input = validateMemoryGraphScopeRepairInput(JSON.parse(frozen.draft));
      const value = await memoryForTarget(frozenTarget).planMemoryGraphScopeRepair(frozen.workspace, input);
      if (!mounted.current) return;
      const blocked = current.current.target !== frozenTarget || !current.current.available || current.current.sourceVersion !== frozen.sourceVersion
        || current.current.generation !== frozen.scopeGeneration;
      setPrepared({ value, ...frozen }); setInvalidated(blocked); initialGeneration.current = frozen.scopeGeneration;
    } catch (failure) { if (mounted.current) { setError(String(failure)); setInvalidated(true); } }
    finally { lock.current = false; if (mounted.current) setPending(false); }
  };
  const submit = async () => {
    if (lock.current || attemptStarted.current || !canConfirm || !prepared || current.current.target !== frozenTarget || !current.current.available
      || current.current.sourceVersion !== prepared.sourceVersion || current.current.generation !== prepared.scopeGeneration) return;
    const frozen = prepared;
    lock.current = true; attemptStarted.current = true; setAttempted(true); setPending(true); setError(undefined);
    try {
      const result = await memoryForTarget(frozenTarget).confirmMemoryGraphScopeRepair(frozen.workspace, frozen.value, true);
      if (mounted.current) {
        if (current.current.target !== frozenTarget || !current.current.available || current.current.sourceVersion !== frozen.sourceVersion
          || current.current.generation !== frozen.scopeGeneration) {
          setInvalidated(true); setConfirmed(false); setCheckedSources([]); setTypedProject("");
          setReceipt(undefined); setError(label("deliveryUnknown"));
          return;
        }
        setReceipt(result);
        onCommitted();
      }
    } catch (failure) { if (mounted.current) { setError(String(failure)); setInvalidated(true); } }
    finally { lock.current = false; if (mounted.current) setPending(false); }
  };
  const close = () => { if (!lock.current) confirmDiscard(Boolean(draft || workspace || prepared), onClose); };
  return <Modal open title={label("title")} onCancel={close} maskClosable={false} keyboard={!pending} width={720}
    rootClassName="memory-graph-edit" styles={{ body: { maxHeight: "65vh", overflowY: "auto", overflowX: "hidden" } }}
    footer={<Space wrap><Button aria-label={t("common.close")} disabled={pending} onClick={close}>{t("common.close")}</Button>
      <Button aria-label={label("confirm")} type="primary" danger disabled={!canConfirm} loading={pending} onClick={() => void submit()}>{label("confirm")}</Button></Space>}>
    <p style={{ overflowWrap: "anywhere" }}>{t("memoryGraph.frozen", { target: frozenTarget, revision: prepared?.value.plan.expectedRevision ?? "?" })}</p>
    <p role="note">{label("boundary")}</p>
    {(!scopeValid || invalidated) && <Alert type="warning" showIcon message={label("scopeChanged")} />}
    {canRebind && <Button block disabled={inputsLocked} onClick={rebind} style={{ height: "auto", whiteSpace: "normal" }}>{label("rebind")}</Button>}
    <label htmlFor="memory-graph-repair-project">{label("workspace")}</label>
    <Input id="memory-graph-repair-project" value={workspace} disabled={inputsLocked} maxLength={4096} autoComplete="off"
      onChange={(event) => { if (lock.current || attemptStarted.current) return; setWorkspace(event.target.value); setProjectApproved(false); resetApproval(); }} />
    <p className="pane-hint">{label("workspaceHelp")}</p>
    <Checkbox checked={projectApproved} disabled={inputsLocked || !workspace}
      onChange={(event) => { if (lock.current || attemptStarted.current) return; setProjectApproved(event.target.checked); resetApproval(); }}>{label("approveProject")}</Checkbox>
    <label htmlFor="memory-graph-repair-targets">{label("targets")}</label>
    <Input.TextArea id="memory-graph-repair-targets" value={draft} disabled={inputsLocked} maxLength={256 * 1024}
      autoSize={{ minRows: 4, maxRows: 12 }} placeholder={'{"expectedRevision":1,"targets":[{"id":"explicit-legacy-id","expectedRevision":1}]}'}
      onChange={(event) => { if (lock.current || attemptStarted.current) return; setDraft(event.target.value); resetApproval(); }} style={{ fontFamily: "monospace", minWidth: 0 }} />
    <p className="pane-hint">{label("targetsHelp")}</p>
    <Button disabled={inputsLocked || !scopeValid || !projectApproved || !workspace || !draft} onClick={() => void plan()}>{label("plan")}</Button>
    {prepared && <>
      <h3>{label("fullPlan")}</h3>
      <p style={{ overflowWrap: "anywhere" }}>{frozenTarget} · {prepared.workspace} · {prepared.value.projectId}</p>
      <Input.TextArea aria-label={label("fullPlan")} readOnly value={JSON.stringify(prepared.value, null, 2)} autoSize={{ minRows: 6, maxRows: 15 }}
        style={{ fontFamily: "monospace", minWidth: 0 }} />
      <h4>{label("targetApprovals")}</h4>
      <List size="small" dataSource={prepared.value.plan.targets} renderItem={(target) => <List.Item key={target.id}>
        <span style={{ overflowWrap: "anywhere", minWidth: 0 }}>{target.id} · v{target.expectedRevision}</span>
      </List.Item>} />
      <h4>{label("sourceApprovals")}</h4>
      {sources.map((source) => { const value = sourceKey(source.id, source.expectedVersion); return <div key={value} style={{ overflowWrap: "anywhere" }}>
        <Checkbox checked={checkedSources.includes(value)} disabled={pending || invalidated || !inputUnchanged || attempted || !scopeValid}
          onChange={(event) => { setCheckedSources((values) => event.target.checked ? [...values, value] : values.filter((item) => item !== value)); setConfirmed(false); }}>
          {source.id} · v{source.expectedVersion} → {prepared.value.projectId}
        </Checkbox>
      </div>; })}
      <Checkbox checked={confirmed} disabled={pending || !allSources || invalidated || !inputUnchanged || attempted || !scopeValid}
        onChange={(event) => setConfirmed(event.target.checked)}>{label("confirmAll")}</Checkbox>
      <Input aria-label={label("typeProject")} placeholder={label("typeProject")} value={typedProject} disabled={pending || invalidated || attempted || !scopeValid}
        onChange={(event) => setTypedProject(event.target.value)} autoComplete="off" maxLength={4096} />
    </>}
    {receipt && <Alert type="success" message={label("completed")} description={<pre style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}>{JSON.stringify(receipt, null, 2)}</pre>} />}
    {(error || attempted) && <Alert type={error ? "error" : "info"} message={error ?? label("draftKept")} description={label("draftKept")} />}
  </Modal>;
}
