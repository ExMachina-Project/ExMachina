export const superAgentZh = {
  "superAgent.delivered": "深度委托 · 交付输出",
  "superAgent.needs_decision": "深度委托 · 需要决策",
  "superAgent.blocked": "深度委托 · 无法继续",
  "superAgent.observational": "这是本轮输出的停机呈现，不表示用户已验收，也不会授权继续执行、重试或解除审批。",
} as const;

export const superAgentEn: Record<keyof typeof superAgentZh, string> = {
  "superAgent.delivered": "Deep delegation · Delivery output",
  "superAgent.needs_decision": "Deep delegation · Decision needed",
  "superAgent.blocked": "Deep delegation · Unable to continue",
  "superAgent.observational": "This labels the run's output, not user acceptance. It does not authorize further execution, retries, or bypassing approval.",
};
