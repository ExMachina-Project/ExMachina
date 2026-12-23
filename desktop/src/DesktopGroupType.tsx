import { useEffect, useState } from "react";
import { Alert, Modal, Spin } from "antd";
import type { ExmClient } from "../../client/src/api/client";
import type { GroupMeta } from "../../client/src/api/core";
import { GroupTypeControl } from "../../client/src/components/GroupTypeControl";
import { desktopTranslate as t } from "./projects";

/** groupId在打开时冻结；侧栏切换不把确认框重定向到别的组。 */
export function DesktopGroupType({ api, groupId, onClose, onChanged }: {
  api: ExmClient["api"]; groupId: string; onClose: () => void; onChanged: () => void | Promise<void>;
}) {
  const [group, setGroup] = useState<GroupMeta>(); const [error, setError] = useState(""); const [busy, setBusy] = useState(false);
  useEffect(() => {
    let current = true;
    void api.groups().then((result) => {
      const matches = result.groups.filter((item) => item.id === groupId);
      if (matches.length !== 1) throw new Error("原组已不存在或标识重复，请重新读取目录。");
      if (current) setGroup(matches[0]);
    }).catch((failure: unknown) => { if (current) setError(String(failure)); });
    return () => { current = false; };
  }, [api, groupId]);
  return <Modal open title={t("peer.type")} footer={null} closable={!busy} maskClosable={!busy} keyboard={!busy} onCancel={onClose}>
    <p>{group?.name ?? groupId} · {groupId}</p>
    {error && <Alert type="error" title={error} />}
    {group ? <GroupTypeControl api={api} group={group} t={t} onBusyChange={setBusy}
      onConverted={async (next) => { setGroup(next); await onChanged(); }} /> : !error && <Spin />}
  </Modal>;
}
