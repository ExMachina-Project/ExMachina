/** 危险确认捕获资源 ID；侧栏或页面默认变化不会改变本次停止对象。 */
import { useRef, useState } from "react";
import { Alert, Button, Modal, message } from "antd";
import { api } from "../api";
import { useT } from "../i18n/core";

export function SessionStopButton({ sessionId, running }: { sessionId?: string | null; running: boolean }) {
  const t = useT();
  const pending = useRef(false);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<{ id: string; message: string } | null>(null);
  if (!sessionId || !running) return null;
  return <><Button danger size="small" loading={busy} onClick={() => {
    if (pending.current) return;
    const id = sessionId;
    pending.current = true;
    Modal.confirm({ title: t("scope.stopTitle"), content: id, okText: t("chat.stop"), cancelText: t("common.cancel"),
      okButtonProps: { danger: true },
      onCancel: () => { pending.current = false; },
      onOk: async () => {
        setBusy(true);
        try { await api.stopSession(id); setFailure(null); }
        catch (error) {
          const detail = `${id} · ${String(error)} · ${t("scope.stopUnconfirmed")}`;
          setFailure({ id, message: detail }); message.error(detail);
          // 结束旧确认；未知停止不冒充已停止，也不向static Modal泄漏拒绝或自动重发。
        }
        finally { setBusy(false); }
      },
      afterClose: () => { pending.current = false; },
    });
  }}>{t("chat.stop")}</Button>{failure?.id === sessionId && <Alert type="error" title={failure.message} />}</>;
}
