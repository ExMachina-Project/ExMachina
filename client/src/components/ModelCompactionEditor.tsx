import { useCallback, useId, useLayoutEffect, useMemo, useState } from "react";
import { Alert, Input, Select, Typography } from "antd";
import type { LlmProfile, ProfileModelInput, GatewayConfig } from "../api/core";
import type { ExmClient } from "../api/client";
import type { Translate } from "../translate";
import { initialTrigger, percent, prepareCatalog, type TriggerDraft, type TriggerIssue } from "../modelCompactionDraft";

type PolicyApi = Pick<ExmClient["api"], "supportsModelCompaction" | "getConfig">;
type Current = { state: "loading" | "error" | "ready"; supported?: boolean; ratio?: number; experiments?: GatewayConfig["experiments"] };

/** 状态限定在一个打开的档案快照。切换网关、重读或关闭会淘汰在途结果。 */
export function useModelPolicies(api: PolicyApi | undefined, profile: LlmProfile | null, active: boolean) {
  const [current, setCurrent] = useState<Current>({ state: "loading" });
  const [drafts, setDrafts] = useState(new Map<string, TriggerDraft>());
  const original = useMemo(() => new Map(profile?.models.map(m => [m.model, m.compactionTrigger])), [profile]);
  const reset = useCallback(() => setDrafts(new Map()), []);
  useLayoutEffect(() => {
    setCurrent({ state: "loading" });
    if (!active || !api) return;
    const controller = new AbortController();
    void Promise.all([api.supportsModelCompaction(controller.signal), api.getConfig()]).then(([supported, config]) => {
      if (controller.signal.aborted) return;
      const ratio = config.compaction?.triggerRatio;
      if (supported && (typeof ratio !== "number" || !Number.isFinite(ratio) || ratio < 0 || ratio > 1)) {
        setCurrent({ state: "error" }); return;
      }
      setCurrent({ state: "ready", supported, ratio, experiments: config.experiments });
    }).catch(() => { if (!controller.signal.aborted) setCurrent({ state: "error" }); });
    return () => controller.abort();
  }, [api, active, profile]);
  const writable = current.state === "ready" && !!current.supported && !!profile?.revision?.trim();
  return {
    current, writable, drafts,
    reset,
    draft: (model: string) => drafts.get(model) ?? initialTrigger(original.get(model)),
    change: (model: string, next: TriggerDraft) => {
      if (!writable || !model || model.trim() !== model) return;
      const initial = initialTrigger(original.get(model));
      setDrafts(previous => {
        const changed = new Map(previous);
        if (next.mode === initial.mode && next.value === initial.value) changed.delete(model);
        else changed.set(model, next);
        return changed;
      });
    },
    catalog: (rows: readonly ProfileModelInput[]) => prepareCatalog(rows, original, drafts),
  };
}
export type ModelPolicies = ReturnType<typeof useModelPolicies>;

export function policyError(issue: TriggerIssue, t: Translate) {
  switch (issue.code) {
    case "invalid-model": return t("compact.invalidModel");
    case "duplicate-model": return t("compact.duplicate");
    case "invalid-ratio": return t("compact.badRatio");
    case "invalid-turns": return t("compact.badTurns");
    case "unknown-window": return t("compact.badWindow");
    default: return t("compact.invalid");
  }
}

export function policySummary(policies: ModelPolicies, model: string, t: Translate) {
  const { mode, value } = policies.draft(model);
  if (mode === "turns") return t("compact.turnsValue", { n: value });
  if (mode === "context") return t("compact.contextValue", { n: value });
  const ratio = policies.current.ratio;
  return t("compact.inherit") + (ratio === undefined ? "" : " · " + (ratio === 0 ? t("compact.noRatio") : percent(ratio) + "%"));
}

export function ModelCompactionHelp({ policies, t }: { policies: ModelPolicies; t: Translate }) {
  const { ratio, state, experiments } = policies.current;
  const experiment = experiments?.contextPruning ? "compact.pruning" : experiments?.slidingContextWindow ? "compact.sliding" : experiments?.dynamicCompaction ? "compact.dynamic" : null;
  return <div style={{ marginBlock: 10, lineHeight: 1.6 }}>
    {!policies.writable && <Alert type={state === "error" ? "warning" : "info"} showIcon
      title={t(state === "loading" ? "compact.loading" : state === "error" ? "compact.readError" : "compact.unsupported")} />}
    {ratio !== undefined && <div>{ratio === 0 ? t("compact.globalOff") : t("compact.global", { n: percent(ratio) })}</div>}
    {experiment && <Typography.Text type="warning">{t(experiment)}</Typography.Text>}
    <div><Typography.Text type="secondary">{t("compact.help")}</Typography.Text></div>
  </div>;
}

export function ModelCompactionEditor({ policies, model, issue, busy, t }: {
  policies: ModelPolicies; model: string; issue?: TriggerIssue; busy: boolean; t: Translate;
}) {
  const id = useId();
  const { mode, value } = policies.draft(model);
  const disabled = busy || !policies.writable || !model || model.trim() !== model || issue?.code === "duplicate-model";
  const context = mode === "context";
  const label = t(context ? "compact.percent" : "compact.every");
  return <div className="model-compaction-editor" style={{ marginBlock: 12, minWidth: 0 }}>
    <div style={{ display: "grid", gridTemplateColumns: "repeat(auto-fit, minmax(min(100%, 172px), 1fr))", gap: 10 }}>
      <div><label htmlFor={id}>{t("compact.mode")}</label>
        <Select id={id} aria-label={t("compact.mode")} style={{ width: "100%" }} value={mode} disabled={disabled}
          options={(["inherit", "context", "turns"] as const).map(value => ({ value, label: t("compact." + value) }))}
          onChange={mode => policies.change(model, { mode, value: "" })} /></div>
      {mode !== "inherit" && <div><label htmlFor={id + "-value"}>{label}</label>
        <Input id={id + "-value"} aria-label={label} value={value} disabled={disabled} inputMode={context ? "decimal" : "numeric"}
          aria-invalid={!!issue} aria-describedby={issue ? id + "-error" : undefined} status={issue ? "error" : undefined}
          maxLength={24} placeholder={context ? "10–95" : "8"} onChange={e => policies.change(model, { mode, value: e.target.value })} /></div>}
    </div>
    {issue && <Typography.Text id={id + "-error"} role="alert" type="danger">{policyError(issue, t)}</Typography.Text>}
  </div>;
}
