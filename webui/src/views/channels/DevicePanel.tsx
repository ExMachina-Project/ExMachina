/** 只在用户绑定后读取；设备、授权和远程 Agent 连边互不代替。 */
import React, { useLayoutEffect, useRef, useState } from "react";
import { Alert, Button, Card, Checkbox, Input, InputNumber, Modal, Select, Tag, Typography } from "antd";
import { devicesApi, DeviceApiError, type DeviceCapability, type DeviceCandidate, type DeviceCommand, type DeviceDirectory, type DeviceSnapshot, type DeviceTransport } from "../../api/devices";
import { useExm } from "../../store";
import { useT } from "../../i18n/core";
import { useUnsavedChanges } from "../../settingsNavigation";
import { GrantFacts, type DeviceScope } from "./DeviceFacts";
import { DeviceActivities } from "./DeviceActivities";
import { DeviceInventory } from "./DeviceInventory";

type Binding = Pick<DeviceScope, "session" | "workspace">;
type Draft = { kind: "pair" | "grant" | "audio_play" | "camera_capture" | "unpair" | "revoke"; device: DeviceCandidate; capabilities: DeviceCapability[]; asset: string };
type Outcome = "pending" | "succeeded" | "failed" | "unsupported" | "unknown";
type Result = { state: Outcome; action: string; id?: string; code?: string };
const actionName = { pair: "pair", grant: "grant", audio_play: "play", camera_capture: "capture", unpair: "unpair", revoke: "revoke",
  connect: "connect", disconnect: "disconnect", discover: "discover", confirm_camera: "capture", cancel: "cancel" } as const;

export function DevicePanel({ onScope, hint }: { onScope: (scope: DeviceScope | null) => void; hint?: { id: string } }): React.ReactElement {
  const t = useT();
  const hintText = useRef<HTMLParagraphElement>(null);
  useLayoutEffect(() => {
    if (hint) hintText.current?.focus();
  }, [hint]);
  const selected = useExm((s) => s.selectedSession);
  const connected = useExm((s) => s.wsConnected && !s.sessionLoading && !s.sessionError);
  const [bound, setBound] = useState<Binding | null>(null);
  const [data, setData] = useState<DeviceDirectory | null>(null);
  const [agent, setAgent] = useState("");
  const [transport, setTransport] = useState<DeviceTransport>("bluetooth");
  const [scope, setScope] = useState(""); const [duration, setDuration] = useState<number | null>(10);
  const [draft, setDraft] = useState<Draft | null>(null);
  // 表单可以保留，但重读目录（即使内容相同）不能为旧决定重新签发执行权限。
  const [decision, setDecision] = useState<DeviceDirectory | null>(null);
  const discoveryOpen = !!decision && !draft;
  const [busy, setBusy] = useState(false); const [reading, setReading] = useState(false);
  const [stale, setStale] = useState(false); const [readError, setReadError] = useState("");
  const [result, setResult] = useState<Result | null>(null);
  const [confirmation, setConfirmation] = useState("");
  const [activityBusy, setActivityBusy] = useState(false);
  const [discardPrompt, setDiscardPrompt] = useState(false);
  const revision = useRef(0);
  const readingNow = useRef<AbortController | null>(null);
  const writing = useRef<AbortController | null>(null);
  const snapshot = useRef<DeviceDirectory | null>(null);
  const ready = useRef(false);
  const dialog = !!decision;
  const retired = dialog && decision !== data;
  const draftLocked = busy || stale || reading || retired || discardPrompt;
  useUnsavedChanges(dialog, busy);

  // 直接观察每一次选择和断线；React 合并渲染后的 A→B→A 不能复活旧确认。
  useLayoutEffect(() => {
    const unsubscribe = useExm.subscribe((state, old) => {
      const switched = state.sessionSelectionRevision !== old.sessionSelectionRevision || state.wsConnected !== old.wsConnected;
      if (!switched && state.deviceVersion === old.deviceVersion) return;
      ready.current = false; setStale(true); onScope(null);
      readingNow.current?.abort(); readingNow.current = null; setReading(false);
      if (switched) writing.current?.abort();
    });
    return () => {
      unsubscribe(); ready.current = false;
      readingNow.current?.abort(); readingNow.current = null;
      writing.current?.abort(); writing.current = null;
    };
  }, [onScope]);

  const load = async (binding: Binding) => {
    readingNow.current?.abort(); const abort = new AbortController(); readingNow.current = abort;
    ready.current = false; setReading(true); setReadError("");
    try {
      const next = await devicesApi.list(binding.workspace, abort.signal);
      if (readingNow.current !== abort) return;
      snapshot.current = next; ready.current = true; setData(next); setStale(false);
      onScope({ ...binding, revision: ++revision.current });
    } catch (error) {
      if (readingNow.current !== abort) return;
      setReadError(error instanceof DeviceApiError ? error.code : "read_failed"); setStale(true); onScope(null);
    } finally { if (readingNow.current === abort) { readingNow.current = null; setReading(false); } }
  };
  const bind = () => {
    if (!connected || !selected?.workspace || writing.current || dialog) return;
    const binding = { session: selected.id, workspace: selected.workspace };
    if (bound?.workspace !== binding.workspace || bound.session !== binding.session) {
      snapshot.current = null; setData(null); setAgent(""); setScope(""); setResult(null); setConfirmation(""); setStale(false); onScope(null);
    }
    setBound(binding); void load(binding);
  };
  const current = !!bound && !!data && !data.admissionClosed && connected && !stale && !busy && !activityBusy && !reading;
  const enabled = current && data.enabled;
  const subject = { agentId: agent.trim(), sessionId: bound?.session ?? "" };
  const permitted = (item: DeviceSnapshot, capability: DeviceCapability) => enabled && item.record.enabled
    && item.record.grants.some((g) => !g.revokedAt && g.agentId === subject.agentId && (!g.sessionId || g.sessionId === subject.sessionId) && g.capabilities.includes(capability))
    && data.adapters.some((adapter) => adapter.id === item.record.adapterId && adapter.available && adapter.transports.includes(item.record.transport)
      && adapter.capabilities.includes(capability)) && (capability === "image_capture" || item.runtime.status === "connected");

  const run = async (command: DeviceCommand) => {
    if (!bound || !current || !ready.current || snapshot.current !== data || writing.current || retired) return;
    if (!enabled && !["unpair", "revoke", "disconnect"].includes(command.kind)) return;
    const binding = bound; const abort = new AbortController(); writing.current = abort;
    const version = useExm.getState().deviceVersion;
    const selection = useExm.getState().sessionSelectionRevision;
    const action: string = actionName[command.kind];
    let sent = false; let confirmationId: string | undefined;
    const dispatch = () => {
      const state = useExm.getState();
      // 唯一允许夹在两个 POST 之间的失效事件是本次一次性确认自身的审计。
      const ownConfirmation = command.kind === "confirm_camera" && confirmationId && state.deviceVersion === version + 1
        && state.deviceConfirmation?.request === confirmationId && state.deviceConfirmation.session === binding.session
        && state.deviceConfirmation.device === command.deviceId;
      if (!state.wsConnected || state.sessionLoading || state.sessionError || state.sessionSelectionRevision !== selection
        || state.deviceVersion !== version && !ownConfirmation) throw new Error();
      sent = true;
    };
    ready.current = false; setBusy(true); setResult({ state: "pending", action }); setConfirmation(""); setDiscardPrompt(false);
    try {
      let receipt = await devicesApi.command(binding.workspace, command, abort.signal, dispatch);
      if (command.kind === "confirm_camera") {
        abort.signal.throwIfAborted();
        confirmationId = receipt.requestId; setConfirmation(confirmationId);
        receipt = await devicesApi.command(binding.workspace, { kind: "camera_capture", deviceId: command.deviceId, subject: command.subject }, abort.signal, dispatch);
      }
      abort.signal.throwIfAborted();
      if (writing.current !== abort) return;
      setResult({ state: "succeeded", action, id: receipt.requestId });
      setDraft(null); setDecision(null); setScope(""); setConfirmation(""); onScope(null);
      await load(binding);
    } catch (error) {
      if (writing.current !== abort) return;
      const failure = error instanceof DeviceApiError ? error : null;
      const unknown = failure ? failure.commitUnconfirmed : sent;
      setResult({ state: unknown ? "unknown" : failure?.code === "unsupported" ? "unsupported" : "failed", action,
        id: failure?.requestId ?? confirmationId, code: failure?.code });
      setStale(true); ready.current = false; onScope(null);
    } finally { if (writing.current === abort) { writing.current = null; setBusy(false); } }
  };

  const open = (kind: Draft["kind"], device: DeviceCandidate) => {
    if (!ready.current || snapshot.current !== data) return;
    setResult(null); setConfirmation(""); setDiscardPrompt(false); setDecision(data); setDraft({ kind, device, capabilities: [], asset: "" });
  };
  const destructive = draft?.kind === "unpair" || draft?.kind === "revoke";
  const media = draft?.kind === "audio_play" || draft?.kind === "camera_capture";
  const validDuration = duration !== null && Number.isSafeInteger(duration) && duration >= 1 && duration <= 120;
  const confirmable = !retired && !discardPrompt && result?.state !== "unknown" && (discoveryOpen ? enabled && !!scope.trim() && validDuration : !!draft && (destructive ? current : enabled && !!subject.agentId)
    && (draft.kind !== "audio_play" || !!draft.asset.trim()) && (draft.kind !== "grant" || !!draft.capabilities.length));

  const submit = () => {
    if (!confirmable) return;
    if (discoveryOpen && duration) {
      void run({ kind: "discover", request: { transport, scope: scope.trim(), durationSecs: duration, maxResults: 20 }, confirmed: true }); return;
    }
    if (!draft) return;
    const { kind, capabilities, asset } = draft; const deviceId = draft.device.id;
    if (kind === "camera_capture") void run({ kind: "confirm_camera", deviceId, subject, confirmed: true });
    else if (kind === "pair" || kind === "grant") void run({ kind, deviceId, subject, capabilities, confirmed: true });
    else if (kind === "audio_play") void run({ kind, deviceId, subject, asset: asset.trim() });
    else void run({ kind, deviceId });
  };
  const outcome = result && <Alert data-testid="device-result" type={result.state === "succeeded" ? "success" : result.state === "pending" ? "info" : "warning"}
    title={t(`devices.${result.state}`)} description={[t(`devices.${result.action}`), result.id, result.code].filter(Boolean).join(" · ")} />;
  const invalidate = () => { ready.current = false; setStale(true); onScope(null); };
  const clearDraft = () => { setDraft(null); setDecision(null); setScope(""); setDiscardPrompt(false); };
  const closeDraft = () => {
    if (busy) return;
    if (retired || stale || result?.state === "unknown" || result?.state === "failed") {
      setDiscardPrompt(true);
    } else clearDraft();
  };
  const row = (device: DeviceCandidate, paired?: DeviceSnapshot) => <Card size="small" key={device.id} className="hud" data-device={device.id}>
    <div className="device-row"><Tag>{device.kind}</Tag><b>{device.name}</b><code>{device.id}</code><Tag>{device.transport}</Tag>
      {paired && <><Tag>{paired.runtime.status}</Tag><Tag>{t(paired.record.enabled ? "nexus.enabled" : "nexus.disabled")}</Tag></>}
    </div>
    <div>{device.capabilities.map((cap) => <Tag key={cap}>{cap}</Tag>)}</div>
    {paired && <GrantFacts grants={paired.record.grants} />}
    {paired?.runtime.lastError && <Alert type="warning" title={paired.runtime.lastError.category} />}
    <div className="device-row">
      {!paired ? <Button disabled={!enabled || !subject.agentId} onClick={() => open("pair", device)}>{t("devices.pair")}</Button> : <>
        <Button disabled={!enabled || !paired.record.enabled || !subject.agentId} onClick={() => open("grant", device)}>{t("devices.grant")}</Button>
        <Button disabled={!enabled || !paired.record.enabled || paired.runtime.status === "connected"} onClick={() => void run({ kind: "connect", deviceId: device.id })}>{t("devices.connect")}</Button>
        <Button disabled={!current || paired.runtime.status === "disconnected"} onClick={() => void run({ kind: "disconnect", deviceId: device.id })}>{t("devices.disconnect")}</Button>
        <Button disabled={!current || !paired.record.grants.some((g) => !g.revokedAt)} onClick={() => open("revoke", device)}>{t("devices.revoke")}</Button>
        <Button danger disabled={!current} onClick={() => open("unpair", device)}>{t("devices.unpair")}</Button>
        {device.capabilities.includes("audio_output") && <Button disabled={!permitted(paired, "audio_output")} onClick={() => open("audio_play", device)}>{t("devices.play")}</Button>}
        {device.capabilities.includes("image_capture") && <Button disabled={!permitted(paired, "image_capture")} onClick={() => open("camera_capture", device)}>{t("devices.capture")}</Button>}
      </>}
    </div>
  </Card>;
  return <section className="device-panel" data-testid="device-panel">
    <Typography.Title level={4}>{t("devices.title")}</Typography.Title>
    {hint && <p tabIndex={-1} ref={hintText}>{t("nexus.catalogDeviceHint", { id: hint.id })}</p>}
    <Alert type="warning" showIcon title={t("devices.privacy")} />
    <details className="device-support">
      <summary>{t("devices.support")}</summary>
      <p>{t("devices.host")}</p>
      <ul>
        <li>{t("devices.speakerSupport")}</li>
        <li>{t("devices.cameraSupport")}</li>
      </ul>
      <p>{t("devices.grantSupport")}</p>
    </details>
    <div className="device-row">
      <Button disabled={!connected || busy || activityBusy || dialog || reading || !selected?.workspace || !!selected.archivedAt || !!selected.collaborationId || !!selected.parentSession && selected.parentUpto == null}
        onClick={bind}>{t("devices.bind")}</Button>
      {bound && <Button aria-label={t("common.refresh")} loading={reading} disabled={!connected || busy || activityBusy || reading || dialog} onClick={() => void load(bound)}>{t("common.refresh")}</Button>}
    </div>
    {!bound ? <p>{t("devices.noSession")}</p> : <>
      <p>{t("devices.binding", { session: bound.session, workspace: bound.workspace })}</p>
      <label>{t("devices.agent")}<Input aria-label={t("devices.agent")} maxLength={128} value={agent} disabled={busy || dialog || activityBusy} onChange={(event) => setAgent(event.target.value)} /></label>
    </>}
    {data && !data.enabled && !data.admissionClosed && <Alert type="info" title={t("devices.disabled")} />}
    {data?.admissionClosed && <Alert type="error" title={t("devices.closed")} />}
    {!dialog && outcome}
    {bound && !busy && stale && <Alert type="warning" title={t(data ? "devices.stale" : "devices.readFailed")} description={readError || undefined} />}
    {data && bound && <>
      <div className="device-row">{data.adapters.map((adapter) => <Tag key={adapter.id}>{adapter.id}: {adapter.status} · {t(adapter.available ? "devices.available" : "devices.unavailable")}</Tag>)}
        <Button disabled={!enabled} onClick={() => { if (ready.current && snapshot.current === data) { setResult(null); setDecision(data); } }}>{t("devices.discover")}</Button>
      </div>
      {subject.agentId && !dialog && !busy && !reading && <DeviceActivities key={JSON.stringify([bound, agent])} workspace={bound.workspace} subject={subject}
        items={stale ? undefined : data.activeRequests} onCancelStart={invalidate} onBusy={setActivityBusy} />}
      <DeviceInventory key={JSON.stringify([bound.session, bound.workspace])} data={data} renderDevice={row} />
    </>}
    <Modal open={dialog} className="device-dialog" title={draft ? `${t(`devices.${actionName[draft.kind]}`)} · ${draft.device.name}` : t("devices.discover")}
      onCancel={closeDraft} closable={!busy} cancelButtonProps={{ disabled: busy }}
      confirmLoading={busy} okText={t("devices.confirm")} okButtonProps={{ "aria-label": t("devices.confirm"), disabled: !confirmable }} onOk={submit}>
      <strong>{t("devices.title")}</strong>
      {discoveryOpen && <>
        <Alert type="warning" title={t("devices.confirmDiscovery")} />
        <p>{bound?.session} · {bound?.workspace}</p>
        <label>{t("devices.transport")}<Select aria-label={t("devices.transport")} style={{ width: "100%" }} value={transport} disabled={draftLocked}
          onChange={(value) => { setTransport(value); setScope(""); }} options={["bluetooth", "system_audio", "wifi_http_jpeg", "onvif_snapshot"].map((value) => ({ value, label: value }))} /></label>
        <label>{t("devices.scope")}<Input aria-label={t("devices.scope")} autoComplete="off" value={scope} disabled={draftLocked} maxLength={256} onChange={(event) => setScope(event.target.value)} /></label>
        <label>{t("devices.duration")}<InputNumber aria-label={t("devices.duration")} min={1} max={120} value={duration} disabled={draftLocked} onChange={setDuration} /></label>
      </>}
      {draft && <>
        <Alert type="warning" title={t(destructive ? "devices.allGrants" : draft.kind === "camera_capture" ? "devices.captureWarning" : draft.kind === "audio_play" ? "devices.audioWarning" : "devices.subject")} />
        <p>{bound?.session} · {bound?.workspace} · {destructive ? t("devices.allAgents") : subject.agentId} · {draft.device.id}</p>
        {(draft.kind === "pair" || draft.kind === "grant") && <label>{t("devices.capabilities")}<Checkbox.Group value={draft.capabilities} options={draft.device.capabilities}
          onChange={(values) => setDraft({ ...draft, capabilities: values as DeviceCapability[] })} disabled={draftLocked} /></label>}
        {draft.kind === "audio_play" && <label>{t("devices.asset")}<Input aria-label={t("devices.asset")} maxLength={512} disabled={draftLocked} value={draft.asset} onChange={(event) => setDraft({ ...draft, asset: event.target.value })} /></label>}
        {media && busy && bound && <>
          <p>{t(draft.kind === "audio_play" ? "devices.playing" : "devices.capturing")}</p>
          {confirmation && <p>{t("devices.confirmationPending")} · {confirmation}</p>}
          <DeviceActivities workspace={bound.workspace} subject={subject} device={draft.device.id} capability={draft.kind === "audio_play" ? "audio_output" : "image_capture"} onCancelStart={invalidate} />
        </>}
      </>}
      {dialog && outcome}
      {retired && !stale && <Alert type="warning" title={t("devices.retired")} />}
      {stale && !busy && <Alert type="error" title={t("devices.reload")} />}
      {stale && !busy && bound && <Button loading={reading} disabled={reading || !connected} onClick={() => void load(bound)}>{t("devices.readAgain")}</Button>}
      {discardPrompt && <Alert className="device-discard-prompt" type="warning" title={t("devices.discardDraftTitle")} description={t("devices.discardDraftBody")}
        action={<div className="device-row"><Button onClick={() => setDiscardPrompt(false)}>{t("devices.keepEditing")}</Button>
          <Button danger onClick={clearDraft}>{t("devices.discardDraft")}</Button></div>} />}
    </Modal>
  </section>;
}
