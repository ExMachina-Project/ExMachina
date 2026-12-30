/** 页面可覆盖或清除默认筛选；局部选择永不反写侧栏。 */
import { useState } from "react";
import { Alert, Button, Select } from "antd";
import { targetKey, type OperationTarget } from "../../../client/src/operationContext";
import { refreshOperationDirectory, useOperationContext } from "../operationContext";
import { useT } from "../i18n/core";
import { ReadState } from "./PageState";

const selectionKey = (target: OperationTarget) => `target:${targetKey(target)}`;

export function useOperationFilter(initial: "all" | "default" = "default") {
  const t = useT();
  const [local, setLocal] = useState<{ selection: string; target: OperationTarget | null }>({ selection: initial, target: null });
  const { target, directory, hasDirectory, status, error: directoryError } = useOperationContext((state) => state);
  const { selection } = local;
  const chosen = selection === "default" ? target : directory.find((item) => selectionKey(item) === selection) ?? local.target;
  const binding = chosen ? chosen.kind === "single" ? `single:${chosen.id}` : chosen.id : null;
  const enabled = selection === "all" || Boolean(chosen && status === "ready" && directory.some((item) => item.kind === chosen.kind && item.id === chosen.id));
  const loading = selection !== "all" && (status === "idle" || status === "loading");
  const error = selection === "all" || loading ? null : status === "error"
    ? t("operation.failed", { error: directoryError ?? t("read.failed") }) : !chosen ? t("operation.pickTarget") : !enabled ? t("operation.unavailable") : null;
  const setSelection = (value: string) => setLocal({ selection: value, target: directory.find((item) => selectionKey(item) === value) ?? null });
  return { selection, setSelection, binding, enabled, directory, hasDirectory, target, chosen, loading, error, status,
    queryKey: JSON.stringify([selection, binding]), source: selection === "default" ? "default" as const : "override" as const };
}

export function OperationFilter({ filter }: { filter: ReturnType<typeof useOperationFilter> }) {
  const t = useT();
  const label = (target: OperationTarget) => `${target.name} · ${t(target.kind === "single" ? "operation.single" : "operation.group")} · ${target.id}`;
  return <div className="operation-filter"><Select size="small" showSearch optionFilterProp="label" loading={filter.loading}
    status={filter.error ? filter.status === "error" ? "error" : "warning" : undefined}
    aria-label={t("scope.filter")} value={filter.selection} onChange={filter.setSelection}
    options={[
      { value: "default", label: `${t("scope.default")} · ${filter.target ? label(filter.target) : t("operation.none")}` },
      { value: "all", label: t("scope.all") },
      ...filter.directory.map((item) => ({ value: selectionKey(item), label: label(item), disabled: filter.status !== "ready" })),
      ...(filter.selection.startsWith("target:") && filter.chosen && !filter.directory.some((item) => selectionKey(item) === filter.selection)
        ? [{ value: filter.selection, label: `${label(filter.chosen)} · ${t("operation.unavailable")}`, disabled: true }] : []),
    ]} />
    <ReadState loading={filter.loading} hasData={filter.hasDirectory} />
    {filter.error && <Alert className="page-read-state" data-read-state="blocked" type={filter.status === "error" ? "error" : "warning"} showIcon title={filter.error}
      action={<Button size="small" onClick={() => void refreshOperationDirectory()}>{t("operation.refresh")}</Button>} />}
  </div>;
}
