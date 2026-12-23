/** 编排 DAG 渲染（原任务图）（GraphView 与聊天页内嵌卡共享）。
 *
 *  自绘 SVG 按拓扑深度分层；节点点击弹详情 Drawer。布局算法与状态色
 *  原样抽自 GraphView（graph-dag 视图），两处呈现同一渲染口径。
 */
import React, { useId, useMemo, useState } from "react";
import { Button, Drawer, Tag, Typography } from "antd";
import { useT } from "../i18n/core";
import type { TaskNode, TaskStatus, TaskGraph } from "../types";
import { useIsNarrow } from "../useIsNarrow";

/** 状态 → 纯色（扁平硬朗口径：白/灰阶 + 五个语义纯色，无渐变） */
const STATUS_COLORS: Record<TaskStatus, string> = {
  pending: "#59626f",
  ready: "#aeb7c4",
  dispatched: "#7c8695",
  running: "#7c8cff",
  syncing: "#a9b4ff",
  done: "#f2f5f9",
  blocked: "#f87171",
  failed: "#f87171",
  arbitrating: "#fbbf24",
  cancelled: "#333b46",
};

const NODE_W = 180;
const NODE_H = 56;
const GAP_X = 60;
const GAP_Y = 24;

function depthOf(n: TaskNode, byId: Map<string, TaskNode>, memo: Map<string, number>, visiting = new Set<string>()): number {
  if (memo.has(n.id)) return memo.get(n.id)!;
  if (visiting.has(n.id)) return 0;
  visiting.add(n.id);
  if (n.dependsOn.length === 0) {
    memo.set(n.id, 0);
    return 0;
  }
  const d = Math.max(
    ...n.dependsOn.map((dep) => {
      const parent = byId.get(dep);
      return parent ? depthOf(parent, byId, memo, visiting) + 1 : 1;
    }),
  );
  memo.set(n.id, d);
  visiting.delete(n.id);
  return d;
}

export function TaskGraphDag({ graph }: { graph: TaskGraph }): React.ReactElement {
  const t = useT();
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const selected = graph.nodes.find((node) => node.id === selectedId) ?? null;
  const [zoom, setZoom] = useState(1);
  const narrow = useIsNarrow();
  const arrowId = useId().replace(/:/g, "");

  const layout = useMemo(() => {
    if (!graph?.nodes?.length) return null;
    const byId = new Map(graph.nodes.map((n) => [n.id, n]));
    const memo = new Map<string, number>();
    const layers = new Map<number, TaskNode[]>();
    for (const n of graph.nodes) {
      const d = depthOf(n, byId, memo);
      if (!layers.has(d)) layers.set(d, []);
      layers.get(d)!.push(n);
    }
    const pos = new Map<string, { x: number; y: number }>();
    for (const [d, nodes] of layers) {
      nodes.forEach((n, i) => {
        pos.set(n.id, { x: d * (NODE_W + GAP_X) + 20, y: i * (NODE_H + GAP_Y) + 20 });
      });
    }
    const width = (Math.max(...layers.keys()) + 1) * (NODE_W + GAP_X) + 40;
    const height = Math.max(...[...layers.values()].map((l) => l.length)) * (NODE_H + GAP_Y) + 40;
    return {
      pos,
      width,
      height,
      depth: Math.max(...layers.keys()) + 1,
      edges: graph.nodes.flatMap((n) => n.dependsOn.map((d) => [d, n.id] as const)),
    };
  }, [graph]);

  if (!layout) return <></>;

  return (
    <>
      <div className="page-toolbar graph-toolbar" role="group" aria-label={t("graph.zoom")}>
        <Button size="small" disabled={zoom <= 0.5} onClick={() => setZoom((value) => Math.max(0.5, value - 0.25))}>−</Button>
        <Button size="small" onClick={() => setZoom(1)}>{Math.round(zoom * 100)}%</Button>
        <Button size="small" disabled={zoom >= 2} onClick={() => setZoom((value) => Math.min(2, value + 0.25))}>+</Button>
      </div>
      <div className="graph-wrap hud">
        <svg
          viewBox={`0 0 ${layout.width} ${layout.height}`}
          preserveAspectRatio="xMinYMin meet"
          className="graph-svg"
          role="group" aria-label={t("graph.nodes")}
          style={{ width: layout.width * zoom, height: layout.height * zoom, maxWidth: "none" }}
        >
          {/* 顶部与左侧坐标刻度：工程图纸的量度参照 */}
          <g className="graph-rule" aria-hidden>
            {Array.from({ length: Math.ceil(layout.width / 40) + 1 }, (_, i) => (
              <line key={`tx${i}`} x1={i * 40} y1={0} x2={i * 40} y2={i % 5 === 0 ? 8 : 4} />
            ))}
            {Array.from({ length: Math.ceil(layout.height / 40) + 1 }, (_, i) => (
              <line key={`ty${i}`} x1={0} y1={i * 40} x2={i % 5 === 0 ? 8 : 4} y2={i * 40} />
            ))}
          </g>
          {layout.edges.map(([from, to]) => {
            const a = layout.pos.get(from);
            const b = layout.pos.get(to);
            if (!a || !b) return null;
            const x1 = a.x + NODE_W;
            const y1 = a.y + NODE_H / 2;
            const x2 = b.x;
            const y2 = b.y + NODE_H / 2;
            const mx = (x1 + x2) / 2;
            return (
              <path
                key={`${from}-${to}`}
                d={`M ${x1} ${y1} C ${mx} ${y1}, ${mx} ${y2}, ${x2} ${y2}`}
                fill="none"
                stroke="var(--line-strong)"
                strokeWidth={1.4}
                markerEnd={`url(#${arrowId})`}
              />
            );
          })}
          <defs>
            <marker id={arrowId} markerWidth="8" markerHeight="8" refX="7" refY="4" orient="auto">
              <path d="M0,0 L8,4 L0,8 z" fill="var(--line-strong)" />
            </marker>
          </defs>
          {graph.nodes.map((n) => {
            const p = layout.pos.get(n.id)!;
            const color = STATUS_COLORS[n.status];
            return (
              <g key={n.id} transform={`translate(${p.x},${p.y})`} onClick={() => setSelectedId(n.id)} className="graph-node"
                role="button" tabIndex={0} aria-label={`${n.title} · ${n.status} · ${n.id}`}
                onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); setSelectedId(n.id); } }}>
                <title>{n.id} · {n.title} · {n.status} · {n.agentIdentifier}</title>
                {/* 面板：状态色顶轨 + 底部量度刻线 */}
                <rect width={NODE_W} height={NODE_H} rx={0} fill="var(--bg-panel)" stroke="var(--line-strong)" strokeWidth={1} />
                <rect x={0} y={0} width={NODE_W} height={2.5} fill={color} />
                <rect x={0} y={0} width={3} height={NODE_H} fill={color} opacity={0.8} />
                <line x1={10} y1={NODE_H - 6} x2={NODE_W - 10} y2={NODE_H - 6} stroke="var(--line)" strokeWidth={1} />
                <rect x={10} y={NODE_H - 6} width={NODE_W * 0.32} height={2} fill={color} opacity={0.5} />
                <circle cx={16} cy={21} r={3.5} fill={color} />
                <text x={27} y={25} fontSize={12.5} fontWeight={600} fill="var(--text-hi)">
                  {`${n.id} ${n.title}`.slice(0, 16)}{`${n.id} ${n.title}`.length > 16 ? "…" : ""}
                </text>
                <text x={12} y={43} fontSize={10} fill="var(--muted)" fontFamily="var(--mono)" letterSpacing="0.6">
                  {n.agentIdentifier.slice(0, 12)} · {n.status}
                </text>
              </g>
            );
          })}
        </svg>
      </div>
      <details className="graph-node-list" open={narrow}>
        <summary>{t("graph.nodes")} · {graph.nodes.length}</summary>
        <ul>{graph.nodes.map((node) => <li key={node.id}><Button type="link" onClick={() => setSelectedId(node.id)}>{node.title} · {node.status} · {node.id}</Button></li>)}</ul>
      </details>

      <Drawer open={!!selected} onClose={() => setSelectedId(null)} title={selected ? `${selected.id} ${selected.title}` : ""} size={narrow ? "100%" : 420}>
        {selected && (
          <div className="graph-node-detail">
            <p><Tag>{selected.status}</Tag> <b>{selected.agentIdentifier}</b> <Tag>{selected.priority}</Tag></p>
            <Typography.Title level={5}>{t("graph.objective")}</Typography.Title>
            <p>{selected.objective}</p>
            <Typography.Title level={5}>{t("graph.acceptance")}</Typography.Title>
            <ul>{selected.acceptance.map((a, i) => <li key={i}>{a}</li>)}</ul>
            <Typography.Title level={5}>{t("graph.depends")}</Typography.Title>
            <p>{selected.dependsOn.join("、") || t("graph.root")}</p>
            {selected.syncReportId && <p>{t("graph.syncId", { id: selected.syncReportId })}</p>}
          </div>
        )}
      </Drawer>
    </>
  );
}
