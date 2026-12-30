/** 三账面板：任务账 / 证据账 / 风险账 */
import React from "react";
import { Button, Card, Col, List, Row, Tag, message } from "antd";
import { BrandEmpty } from "../components/BrandEmpty";
import { PageHeader } from "../components/PageHeader";
import { useExm } from "../store";
import { useT } from "../i18n/core";
import { ReadState, SessionConnectionState, SessionScope } from "../components/PageState";

const LEVEL_COLORS: Record<string, string> = { A: "red", B: "orange", C: "blue", D: "default" };

/** 账目去重：多个节点常登记同一条风险（mock 场景 4 个节点各记一条同文风险），
 *  原样并列会把一屏刷成重复行。按文本去重并保留首次出现顺序。 */
function dedupe(items: string[] | undefined): string[] {
  if (!items) return [];
  return Array.from(new Set(items));
}

export function LedgerView(): React.ReactElement {
  const t = useT();
  const { ledger, sessionId, selectSession, sessionLoading, sessionError } = useExm();
  const refresh = () => { if (sessionId) void selectSession(sessionId).catch((error) => message.error(String(error))); };

  return (
    <div className="pane-wrap ledger-pane">
      <PageHeader
        en="LEDGER"
        title={t("nav.ledger")}
        desc={t("ledger.desc")}
        scope={<SessionScope />}
        actions={<Button size="small" disabled={!sessionId} loading={sessionLoading} onClick={refresh}>{t("common.refresh")}</Button>}
      />
      <SessionConnectionState sessionId={sessionId} />
      <ReadState loading={sessionLoading} hasData={Boolean(ledger)} error={sessionError} onRetry={refresh} />
      {!ledger && !sessionLoading && !sessionError ? (
        <BrandEmpty description={t("ledger.empty")} className="pane-empty" />
      ) : ledger ? (
        <Row gutter={[16, 16]} className="ledger-wrap">
          <Col xs={24} xl={8}>
            <Card title={t("ledger.taskCard")} size="small" className="hud">
              <p><b>{t("ledger.goal")}</b></p>
              <p>{ledger.task.goal || t("ledger.unset")}</p>
              <p><b>{t("ledger.acceptance")}</b></p>
              <List size="small" dataSource={ledger.task.acceptance} renderItem={(x) => <List.Item>{x}</List.Item>} locale={{ emptyText: t("ledger.none") }} />
              <p><b>{t("ledger.constraints")}</b></p>
              <List size="small" dataSource={ledger.task.constraints} renderItem={(x) => <List.Item>{x}</List.Item>} locale={{ emptyText: t("ledger.none") }} />
              <p><b>{t("ledger.forbidden")}</b></p>
              <List size="small" dataSource={ledger.task.forbidden} renderItem={(x) => <List.Item>{x}</List.Item>} locale={{ emptyText: t("ledger.none") }} />
            </Card>
          </Col>
          <Col xs={24} xl={8}>
            <Card title={t("ledger.evidenceCard")} size="small" className="hud">
              <List
                size="small"
                dataSource={ledger.evidence.confirmed}
                locale={{ emptyText: t("ledger.noEvidence") }}
                renderItem={(e) => (
                  <List.Item className="ledger-evidence-row">
                    <Tag color={LEVEL_COLORS[e.level]}>{e.level}</Tag>
                    <span className="ledger-evidence">{e.text}</span>
                    <details className="ledger-evidence-source"><summary>{t("ledger.source")}</summary><pre tabIndex={0}>{e.source}</pre></details>
                  </List.Item>
                )}
              />
            </Card>
          </Col>
          <Col xs={24} xl={8}>
            <Card title={t("ledger.riskCard")} size="small" className="hud">
              <p><b>{t("ledger.impact")}</b></p>
              <List size="small" dataSource={dedupe(ledger.risk.impact)} renderItem={(x) => <List.Item>{x}</List.Item>} locale={{ emptyText: t("ledger.none") }} />
              <p><b>{t("ledger.blockers")}</b></p>
              <List size="small" dataSource={dedupe(ledger.risk.blockers)} renderItem={(x) => <List.Item>{x}</List.Item>} locale={{ emptyText: t("ledger.none") }} />
              <p><b>{t("ledger.openAssertions")}</b></p>
              <List size="small" dataSource={dedupe(ledger.risk.openAssertions)} renderItem={(x) => <List.Item>{x}</List.Item>} locale={{ emptyText: t("ledger.none") }} />
            </Card>
          </Col>
        </Row>
      ) : null}
    </div>
  );
}
