import type { ReactNode } from "react";
import { Alert, Button, Empty, Spin } from "antd";
import { targetKey } from "../../../client/src/operationContext";
import { refreshOperationScope, useOperationContext, useOperationScope } from "../operationContext";
import { useT } from "../i18n/core";

export function OperationScopedView({ children }: { children: ReactNode }) {
  const t = useT();
  const { target, status, directory } = useOperationContext((state) => state);
  const scope = useOperationScope();
  if (!target) return <Empty className="pane-empty" description={t("operation.pickTarget")} />;
  if (status === "ready" && !directory.some((item) => targetKey(item) === targetKey(target))) {
    return <Alert type="warning" showIcon title={t("operation.unavailable")} />;
  }
  if (scope.key !== targetKey(target) || scope.loading) return <Spin className="pane-empty" />;
  if (scope.error) return <Alert type="error" showIcon title={scope.error} action={<Button onClick={() => void refreshOperationScope()}>{t("common.refresh")}</Button>} />;
  return children;
}
