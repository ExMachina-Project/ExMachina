/** 按冻结对象和明确来源原版本读取，不复用管理图作为正文/外发授权。 */
import React, { useMemo } from "react";
import { Drawer, Tag } from "antd";
import { memoryForTarget } from "../../api/memory";
import { ReadState } from "../../components/PageState";
import { useReadResource } from "../../hooks/useReadResource";
import { useT } from "../../i18n/core";

export function MemoryGraphSourceDetail({ target, sourceId, version, onClose }: {
  target: string; sourceId: string; version: number; onClose: () => void;
}) {
  const t = useT(); const api = useMemo(() => memoryForTarget(target), [target]);
  const resource = useReadResource(`graph-source:${target}:${sourceId}:${version}`, () => api.memoryGraphSource(sourceId, version));
  const source = resource.data;
  return <Drawer open rootClassName="memory-graph-drawer memory-graph-source" title={t("memoryGraph.sourceVersion")} width={520} onClose={onClose}>
    <p className="pane-hint">{t("memoryGraph.sourceFrozen", { target, id: sourceId, version })}</p>
    <ReadState loading={resource.loading} hasData={Boolean(source)} error={resource.error} onRetry={() => void resource.refresh()} />
    {source && <div className="memory-graph-detail">
      <h3>{source.title}</h3><p>{t("memoryGraph.sourceCurrent", { version: source.currentVersion })} · <Tag>{source.kind}</Tag>
        {source.forgotten && <Tag>{t("memoryGraph.forgotten")}</Tag>}</p>
      <p role="note">{t("memoryGraph.sourceMaterialOnly")}</p><pre>{source.body}</pre>
    </div>}
  </Drawer>;
}
