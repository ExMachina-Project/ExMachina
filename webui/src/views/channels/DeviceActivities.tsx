import React, { useLayoutEffect, useRef, useState } from "react";
import { Alert, Button } from "antd";
import { devicesApi, DeviceApiError, type DeviceActiveRequest, type DeviceCapability, type DeviceSubject } from "../../api/devices";
import { useExm } from "../../store";
import { useT } from "../../i18n/core";
import { useUnsavedChanges } from "../../settingsNavigation";

interface ActivityProps {
  workspace: string; subject: DeviceSubject; items?: DeviceActiveRequest[];
  device?: string; capability?: DeviceCapability; onCancelStart: () => void; onBusy?: (busy: boolean) => void;
}

/** 取消使用独立请求，不中断原动作的 HTTP 回执。每次只取消用户选中的 requestId。 */
export function DeviceActivities({ workspace, subject, items, device, capability, onCancelStart, onBusy }: ActivityProps): React.ReactElement {
  const t = useT();
  const [read, setRead] = useState<DeviceActiveRequest[]>();
  const [pending, setPending] = useState(false);
  const [notice, setNotice] = useState("");
  const [stale, setStale] = useState(false);
  const request = useRef<AbortController | null>(null);
  const sent = useRef(new Set<string>());
  const connected = useExm((s) => s.wsConnected && !s.sessionLoading && !s.sessionError);
  const selection = useExm((s) => s.sessionSelectionRevision);
  const version = useExm((s) => s.deviceVersion);
  useUnsavedChanges(false, pending);
  useLayoutEffect(() => {
    const unsubscribe = useExm.subscribe((state, old) => {
      const switched = state.wsConnected !== old.wsConnected || state.sessionSelectionRevision !== old.sessionSelectionRevision;
      if (switched || state.deviceVersion !== old.deviceVersion) setStale(true);
      if (switched) request.current?.abort();
    });
    return () => { unsubscribe(); request.current?.abort(); request.current = null; onBusy?.(false); };
  }, [onBusy]);
  const matches = (item: DeviceActiveRequest) => item.sessionId === subject.sessionId && item.agentId === subject.agentId
    && (!device || item.deviceId === device) && (!capability || item.capability === capability);
  const active = (read ?? items)?.filter(matches);
  const perform = async (item?: DeviceActiveRequest) => {
    const current = () => {
      const s = useExm.getState();
      return s.wsConnected && !s.sessionLoading && !s.sessionError && s.sessionSelectionRevision === selection && s.deviceVersion === version;
    };
    if (request.current || !connected || !current()
      || (item && (stale || !matches(item) || item.cancellationRequested || sent.current.has(item.requestId)))) return;
    const abort = new AbortController(); request.current = abort;
    setPending(true); onBusy?.(true); setNotice("");
    try {
      if (!item) {
        const latest = await devicesApi.list(workspace, abort.signal);
        if (!current()) throw new Error();
        setRead(latest.activeRequests); setStale(false);
      } else {
        const receipt = await devicesApi.command(workspace, { kind: "cancel", subject, requestId: item.requestId, deviceId: item.deviceId }, abort.signal, () => {
          if (!current()) throw new Error();
          sent.current.add(item.requestId); onCancelStart();
        });
        setNotice(`${item.requestId} · ${t("devices.cancelPending")} · ${receipt.requestId}`);
      }
    } catch (error) {
      if (request.current === abort) {
        setStale(true);
        setNotice([item?.requestId, t(item ? "devices.cancelUnknown" : "devices.readFailed"), error instanceof DeviceApiError && error.code].filter(Boolean).join(" · "));
      }
    } finally { if (request.current === abort) { request.current = null; setPending(false); onBusy?.(false); } }
  };
  return <section className="device-activities">
    <Button disabled={!connected || pending} onClick={() => void perform()}>{t("devices.readActive")}</Button>
    {stale && <Alert type="warning" title={t("devices.stale")} />}
    {active?.length === 0 && <p>{t("devices.noActive")}</p>}
    {active?.map((item) => <div key={item.requestId} data-activity={item.requestId}>
      <p>{item.deviceId} · {item.agentId} · {item.sessionId} · {item.capability} · {item.requestId}</p>
      {item.cancellationRequested ? <p>{t("devices.cancelPending")}</p> : <Button danger disabled={stale || !connected || pending || sent.current.has(item.requestId)}
        onClick={() => void perform(item)}>{t("devices.cancel")}</Button>}
    </div>)}
    {notice && <Alert type="warning" title={notice} />}
  </section>;
}
