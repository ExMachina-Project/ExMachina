import { useEffect, useRef, useState } from "react";
import { Alert, Form, Input, Modal, Select } from "antd";
import type { ExmClient } from "../../client/src/api/client";
import { desktopTranslate as t } from "./projects";

/** 显式创建新组，不切换已有项目会话、侧栏目标或启动模型。 */
export function DesktopGroupCreate({ api, onClose, onCreated }: { api: ExmClient["api"]; onClose: () => void; onCreated: () => void }) {
  const [form] = Form.useForm<{ name: string; id?: string; groupType: "hierarchical" | "peer"; memberIds?: string[] }>();
  const [members, setMembers] = useState<{ value: string; label: string }[]>([]);
  const [error, setError] = useState(""); const [busy, setBusy] = useState(false); const pending = useRef(false);
  const [unknown, setUnknown] = useState(false);
  const kind = Form.useWatch("groupType", form);
  useEffect(() => { let current = true; void api.listSingles().then((result) => { if (current) setMembers(result.singles.map((item) => ({ value: item.identifier, label: `${item.name} · ${item.identifier}` }))); }).catch((cause: unknown) => { if (current) setError(String(cause)); }); return () => { current = false; }; }, [api]);
  return <Modal open title="新建智能体组" onCancel={() => { if (!busy) onClose(); }} confirmLoading={busy} okButtonProps={{ disabled: unknown }} maskClosable={false} onOk={async () => {
    if (pending.current || unknown) return;
    pending.current = true;
    let values; try { values = await form.validateFields(); } catch { pending.current = false; return; }
    setBusy(true);
    try { await api.createGroup({ ...values, memberIds: values.groupType === "peer" ? values.memberIds : undefined }); onCreated(); }
    catch (cause) { setError(`${String(cause)} · ${values.groupType === "peer" ? t("peer.createFailed") : t("peer.noReplay")}`); setUnknown(true); }
    finally { pending.current = false; setBusy(false); }
  }}>
    {error && <Alert type="error" title={error} />}
    <Form form={form} layout="vertical" initialValues={{ groupType: "hierarchical" }} disabled={busy || unknown}>
      <Form.Item name="name" label="组名称" rules={[{ required: true, whitespace: true }]}><Input aria-label="组名称" /></Form.Item>
      <Form.Item name="id" label="组标识（可选）" rules={[{ pattern: /^[A-Za-z0-9_-]{1,48}$/ }]}><Input /></Form.Item>
      <Form.Item name="groupType" label={t("peer.type")}><Select aria-label={t("peer.type")} options={[{ value: "hierarchical", label: t("peer.hierarchical") }, { value: "peer", label: t("peer.peer") }]} /></Form.Item>
      {kind === "peer" && <><Form.Item name="memberIds" label={t("peer.members")} rules={[{ required: true, type: "array", min: 2, max: 64 }]}><Select mode="multiple" aria-label={t("peer.members")} options={members} /></Form.Item><p>{t("peer.copyHint")}</p></>}
    </Form>
  </Modal>;
}
