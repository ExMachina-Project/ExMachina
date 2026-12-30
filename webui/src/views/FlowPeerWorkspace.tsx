/** 显式从原聊天流打开的既有任务板/实例证据；不创建第二套任务事实或消息输入。 */
import { useLayoutEffect, useMemo, useRef, useState } from "react";
import { Alert, Button } from "antd";
import { PeerBoard } from "../../../client/src/components/PeerBoard";
import type { PeerApi } from "../../../client/src/api/peer";
import { createPeerApi } from "../../../client/src/api/peer";
import { req } from "../api/core";
import { useExm } from "../store";
import { useT } from "../i18n/core";
import { MessageProcess } from "../components/ProcessSteps";
import { StatementList } from "../components/Statements";
import { PageToolbar, ReadState, ScopeBadge, SessionConnectionState } from "../components/PageState";
import type { FlowPeerLocation } from "./FlowsView";

export interface FlowPeerWorkspaceLocation extends FlowPeerLocation { groupId: string; evidenceSessionId?: string }

export function FlowPeerWorkspace({ location, onBack, onEvidence, navigationFailure }: {
  location: FlowPeerWorkspaceLocation;
  onBack: () => void | Promise<void>;
  onEvidence: (location: FlowPeerLocation & { evidenceSessionId: string }) => void | Promise<void>;
  navigationFailure?: string;
}) {
  const t = useT();
  const selected = useExm((state) => state.selectedSession);
  const selectedId = useExm((state) => state.sessionId);
  const selectionRevision = useExm((state) => state.sessionSelectionRevision);
  const loading = useExm((state) => state.sessionLoading);
  const connected = useExm((state) => state.wsConnected);
  const peerVersion = useExm((state) => state.peerVersion);
  const approvals = useExm((state) => state.approvals);
  const messages = useExm((state) => state.messages);
  const history = useExm((state) => state.sessionHistory);
  const alive = useRef(false);
  useLayoutEffect(() => { alive.current = true; return () => { alive.current = false; }; }, []);
  const [navigationError, setNavigationError] = useState("");
  const scopeError = t("peer.snapshotChanged");
  const activeId = location.evidenceSessionId ?? location.sessionId;
  const invalidated = useRef(false);
  const current = () => {
    const state = useExm.getState(); const session = state.selectedSession;
    const matches = !state.sessionLoading && state.sessionSelectionRevision === location.selectionRevision
      && state.sessionId === activeId && session?.id === activeId && session.workspace === location.workspace
      && session.groupId === location.groupId && session.groupType === "peer" && !session.collaborationId
      && (location.evidenceSessionId ? session.parentSession === location.sessionId && session.parentUpto == null
        : !(session.parentSession && session.parentUpto == null));
    if (!matches) invalidated.current = true;
    return alive.current && !invalidated.current && matches;
  };
  const matchingScope = !loading && selectedId === activeId && selectionRevision === location.selectionRevision
    && selected?.id === activeId && selected.workspace === location.workspace && selected.groupId === location.groupId
    && selected.groupType === "peer" && !selected.collaborationId
    && (location.evidenceSessionId ? selected.parentSession === location.sessionId && selected.parentUpto == null
      : !(selected.parentSession && selected.parentUpto == null));
  if (!matchingScope) invalidated.current = true;
  const matches = matchingScope && !invalidated.current;
  const originalApi = useMemo<PeerApi>(() => {
    const check = (session: string, workspace: string) => {
      if (!current() || location.evidenceSessionId || session !== location.sessionId || workspace !== location.workspace) throw new Error(scopeError);
    };
    const bound = async <T,>(session: string, workspace: string, action: () => Promise<T>): Promise<T> => {
      check(session, workspace);
      try { const result = await action(); check(session, workspace); return result; }
      catch (error) { check(session, workspace); throw error; }
    };
    const original = (run: { groupId: string }) => { if (run.groupId !== location.groupId) throw new Error(scopeError); };
    // feature查询会await；恢复后实际POST/GET发出前还须核原范围，不能只在整个API调用前后检查。
    const peerApi = createPeerApi(<T,>(path: string, init?: RequestInit) => {
      check(location.sessionId, location.workspace); return req<T>(path, init);
    });
    return {
      list: (session, workspace, signal) => bound(session, workspace, async () => { const list = await peerApi.list(session, workspace, signal); list.forEach(original); return list; }),
      detail: (session, run, workspace, signal) => bound(session, workspace, async () => { const result = await peerApi.detail(session, run, workspace, signal); original(result); return result; }),
      control: (session, run, workspace, revision, command, signal) => bound(session, workspace, async () => {
        const result = await peerApi.control(session, run, workspace, revision, command, signal); original(result); return result;
      }),
      recover: (session, run, workspace, revision, signal) => bound(session, workspace, async () => {
        const result = await peerApi.recover(session, run, workspace, revision, signal); original(result); return result;
      }),
    };
    // location是本次显式导航的冻结对象，侧栏及后续选择不得刷新原票据。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [location, scopeError]);
  const navigate = async (action: () => void | Promise<void>, originalRequired = true) => {
    if (!alive.current || originalRequired && !current()) return;
    setNavigationError("");
    // 导航自身可能推进选择revision后失败；错误不是执行票据，仍须让原页面显示。
    // 返回按钮只发起新的显式只读核验，不续旧任务板/证据的权限。
    try { await action(); } catch (error) { if (alive.current) setNavigationError(String(error)); }
  };
  const historyMatches = matches && history.sessionId === activeId && history.selectionRevision === location.selectionRevision;
  return <section data-testid="flow-peer-workspace" data-session-id={location.sessionId} data-workspace={location.workspace}
    style={{ height: "100%", overflow: "auto", minWidth: 0, padding: 12, overflowWrap: "anywhere" }}>
    <PageToolbar><Button disabled={loading} onClick={() => void navigate(onBack, false)}>{t("peer.backToFlow")}</Button><span>{t("peer.manage")}</span></PageToolbar>
    <ScopeBadge source="bound" value={`${location.groupId} · ${location.sessionId} · ${location.workspace}`} />
    <SessionConnectionState sessionId={activeId} />
    {(navigationFailure || navigationError) && <Alert type="error" title={navigationFailure || navigationError} />}
    {!matches && <Alert type="warning" title={scopeError} />}
    {matches && !location.evidenceSessionId && <PeerBoard api={originalApi} sessionId={location.sessionId} workspace={location.workspace}
      groupId={location.groupId} approvals={approvals} refreshVersion={peerVersion} connected={connected} t={t}
      onEvidence={(evidenceSessionId) => void navigate(() => onEvidence({ ...location, evidenceSessionId }))} />}
    {matches && location.evidenceSessionId && <>
      <Alert type="info" title={t("peer.evidenceReadonly")} />
      <p>{location.evidenceSessionId}</p>
      {approvals.filter((item) => item.sessionId === activeId).map((item) => <div className="approval-card flow-approval-card" key={item.approvalId} data-approval-id={item.approvalId}>
        <b>{t("peer.pendingApproval")} · {item.approvalId}</b> · {item.agentId}
        <pre className="approval-cmd" tabIndex={0}>{item.command}</pre>
      </div>)}
      <ReadState loading={historyMatches && history.loading} hasData={historyMatches && history.hasData}
        error={historyMatches ? history.error : null} onRetry={() => { if (current()) void useExm.getState().refreshSessionMessages(activeId); }} />
      {historyMatches && messages.filter((item) => item.sessionId === activeId).map((item) => <article key={item.id} style={{ marginBlock: 12 }}>
        <p>{item.agentId ?? item.role} · {item.createdAt}</p>
        <MessageProcess thinking={item.thinking} steps={item.steps} toolCalls={item.toolCalls}
          labelThinking={(n) => t("chat.usedThinking", { n: String(n) })} labelTools={(n) => t("chat.usedTools", { n: String(n) })} />
        <StatementList statements={item.statements} plain />
      </article>)}
    </>}
  </section>;
}
