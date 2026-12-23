/** 全局速查（Ctrl/Cmd+K）：会话检索与显式页面导航分开，不用改名导航冒充资源操作。
 *  任意视图唤起，检索会话标题与最近 200 条消息；↑/↓ 选择、Enter 打开并定位、
 *  Esc 关闭。与管理页共用 useSessionSearch / Highlight / requestNav 定位链路。 */
import React, { useEffect, useRef, useState } from "react";
import { Input, Modal, Spin } from "antd";
import type { InputRef } from "antd";
import { SearchOutlined } from "@ant-design/icons";
import { useExm } from "../store";
import { useT } from "../i18n/core";
import { relativeTime } from "../time";
import { Highlight, useSessionSearch } from "./sessionSearch";
import { operationContext } from "../operationState";

export interface PalettePage { key: string; labelKey: string; en: string }

export function CommandPalette({ scopeKey, scopeRevision, ready, loading, error, pages, onNavigate }: {
  scopeKey: string | null; scopeRevision: number; ready: boolean; loading: boolean; error: string | null;
  pages: readonly PalettePage[]; onNavigate: (key: string) => boolean;
}): React.ReactElement {
  // 全局快捷键owner不随health/候选读取卸载；页面导航仍只读可用，会话数据未就绪时不查询旧对象。
  const [requestedScope, setRequestedScope] = useState<string | null>(null);
  const token = `${scopeKey}:${scopeRevision}`;
  const canSearch = Boolean(scopeKey) && !error && ready;
  const canOpen = pages.length > 0 || (Boolean(scopeKey) && !error && loading);
  const open = canOpen && requestedScope === token;
  const close = () => setRequestedScope(null);
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!canOpen) return;
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault(); setRequestedScope((previous) => previous === token ? null : token); return;
      }
      const target = event.target as HTMLElement | null;
      const typing = target && (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.isContentEditable);
      if (!typing && event.key === "/" && !event.metaKey && !event.ctrlKey && !event.altKey) {
        event.preventDefault(); setRequestedScope(token);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [canOpen, token]);
  return <PaletteContents key={token} open={open} ready={canSearch} scopeError={error} hasScope={Boolean(scopeKey)}
    onClose={close} pages={pages} onNavigate={onNavigate} />;
}

function PaletteContents({ open, ready, scopeError, hasScope, onClose, pages, onNavigate }: {
  open: boolean; ready: boolean; onClose: () => void; pages: readonly PalettePage[]; onNavigate: (key: string) => boolean;
  scopeError: string | null; hasScope: boolean;
}): React.ReactElement {
  const t = useT();
  const [sel, setSel] = useState(0);
  const [mode, setMode] = useState<"sessions" | "pages">("sessions");
  const [pageQuery, setPageQuery] = useState("");
  const search = useSessionSearch({ limit: 12, enabled: open && ready && mode === "sessions" });
  const selectSession = useExm((st) => st.selectSession);
  const requestNav = useExm((st) => st.requestNav);
  const inputRef = useRef<InputRef>(null);
  const bodyRef = useRef<HTMLDivElement>(null);
  const setQuery = search.setQuery;

  // Esc、点关闭以及再次按快捷键都结束这次速查。下一次默认检索会话，不复用旧页面指令。
  useEffect(() => {
    if (open) return;
    setSel(0);
    setMode("sessions");
    setQuery("");
    setPageQuery("");
  }, [open, setQuery]);

  // 打开后聚焦输入框（Modal 动画结束后再聚焦，避免被遮罩抢走）
  useEffect(() => {
    if (!open || (mode === "sessions" && !ready)) return;
    const id = setTimeout(() => inputRef.current?.focus(), 60);
    return () => clearTimeout(id);
  }, [open, ready, mode]);

  // 结果变化/关键字变化时回到首项
  useEffect(() => {
    setSel(0);
  }, [search.hits, pageQuery, mode]);

  const hits = search.hits ?? [];
  const pageHits = pages.filter((page) => `${t(page.labelKey)} ${page.en}`.toLocaleLowerCase().includes(pageQuery.trim().toLocaleLowerCase()));
  const selectionCount = mode === "sessions" ? hits.length : pageHits.length;
  const moveSelection = (delta: number) => setSel((current) => Math.max(0, Math.min(selectionCount - 1, current + delta)));
  useEffect(() => {
    bodyRef.current?.querySelectorAll<HTMLElement>(".cmd-item")[sel]?.scrollIntoView({ block: "nearest" });
  }, [sel, mode, pageQuery, search.hits]);
  const openPage = (index: number) => {
    const page = pageHits[index];
    // App的同一导航入口负责未保存/正在保存保护；拒绝离开时保留面板、原路由和草稿。
    if (page && onNavigate(page.key)) onClose();
  };
  const openHit = async (idx: number) => {
    const h = hits[idx];
    if (!h || !ready) return;
    // Publish the destination session before requesting message focus. ChatView
    // consumes focus requests while the previous session may still be selected.
    const revision = operationContext.getState().revision;
    await selectSession(h.sessionId);
    if (revision !== operationContext.getState().revision) return;
    requestNav("chat", h.sessionId, h.snippets[0]?.messageId);
    onClose();
  };

  return (
    <Modal
      open={open}
      onCancel={onClose}
      footer={null}
      width={560}
      destroyOnHidden
      className="cmd-palette"
      styles={{ body: { padding: 0 } }}
    >
      <div className="cmd-head">
        <SearchOutlined className="cmd-icon" />
        <Input
          ref={inputRef}
          disabled={mode === "sessions" && !ready}
          variant="borderless"
          placeholder={t(mode === "sessions" ? "palette.placeholder" : "palette.pagePlaceholder")}
          aria-label={t(mode === "sessions" ? "palette.title" : "palette.pages")}
          value={mode === "sessions" ? search.query : pageQuery}
          onChange={(e) => mode === "sessions" ? search.setQuery(e.target.value) : setPageQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return;
            if (e.key === "ArrowDown" || e.key === "ArrowUp") {
              e.preventDefault();
              moveSelection(e.key === "ArrowDown" ? 1 : -1);
            } else if (e.key === "Enter" && (mode === "sessions" ? hits : pageHits).length > 0) {
              e.preventDefault();
              if (mode === "pages") openPage(sel); else void openHit(sel);
            } else if (e.key === "Escape") {
              e.preventDefault();
              onClose();
            }
          }}
        />
        <span className="cmd-scope mono">{t(mode === "sessions" ? "palette.scope" : "palette.pages")}</span>
      </div>
      <div className="cmd-modes" role="tablist" aria-label={t("palette.mode")}>
        {(["sessions", "pages"] as const).map((kind) => <button key={kind} type="button" role="tab" aria-selected={mode === kind}
          onClick={() => setMode(kind)}>{t(kind === "sessions" ? "palette.sessions" : "palette.pages")}</button>)}
      </div>
      <div className="cmd-body" ref={bodyRef}>
        {mode === "pages" ? pageHits.length ? pageHits.map((page, index) => <button type="button" key={page.key} data-page-key={page.key}
          aria-label={t(page.labelKey)} className={`cmd-item cmd-page-item ${index === sel ? "on" : ""}`}
          onMouseMove={() => setSel(index)} onClick={() => openPage(index)}>
          <span className="cmd-item-title">{t(page.labelKey)}</span><span className="cmd-item-meta mono">{page.en}</span>
        </button>) : <div className="cmd-status">{t("palette.pageEmpty")}</div> : scopeError ? (
          <div className="cmd-status">{t("palette.error", { err: scopeError })}</div>
        ) : !hasScope ? <div className="cmd-status">{t("operation.pickTarget")}</div> : !ready || search.loading && hits.length === 0 ? (
          <div className="cmd-status"><Spin size="small" /> {t("palette.loading")}</div>
        ) : search.error ? (
          <div className="cmd-status">{t("palette.error", { err: search.error })}</div>
        ) : !search.query.trim() ? (
          <div className="cmd-status">{t("palette.hint")}</div>
        ) : hits.length === 0 ? (
          <div className="cmd-status">{t("palette.empty")}</div>
        ) : (
          hits.map((h, i) => (
            <button
              key={h.sessionId}
              type="button"
              className={`cmd-item ${i === sel ? "on" : ""}`}
              onMouseEnter={() => setSel(i)}
              onClick={() => void openHit(i)}
            >
              <span className="cmd-item-title">
                <Highlight text={h.title} query={search.query} />
              </span>
              <span className="cmd-item-meta mono">
                {h.messageMatches > 0
                  ? t("sessions.searchHitCount", { n: h.messageMatches })
                  : t("sessions.searchTitleHit")}
                {" · "}
                {relativeTime(h.lastActiveAt)}
              </span>
              {h.snippets[0] && (
                <span className="cmd-item-snippet">
                  <Highlight text={h.snippets[0].text} query={search.query} />
                </span>
              )}
            </button>
          ))
        )}
      </div>
      <div className="cmd-foot mono">{t("palette.hint")}</div>
    </Modal>
  );
}

export default CommandPalette;
