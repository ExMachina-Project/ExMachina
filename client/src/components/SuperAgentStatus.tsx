import { Alert } from "antd";
import type { Translate } from "../translate";
import type { SuperHalt } from "../superAgent";

export function SuperAgentStatus({ halt, sessionId, running, t }: {
  halt: SuperHalt | null; sessionId: string | null; running: boolean; t: Translate;
}) {
  if (!halt || running || halt.sessionId !== sessionId) return null;
  return <Alert className="super-agent-status" role="status" type={halt.kind === "delivered" ? "info" : "warning"}
    title={t(`superAgent.${halt.kind}`)} description={<>{halt.preview && <p>{halt.preview}</p>}<span>{t("superAgent.observational")}</span></>} />;
}
