import { createOperationRequestGuard } from "../../operationRequestScope";
import { useExm, type ExmState } from "../../store";

// 实例管理请求不携带项目/会话头。项目和选择代际只决定哪个页面可消费响应，
// 与侧栏的新操作默认无关。选择尚未完成时不拿旧 workspace 签发新请求。
export function connectionViewKey(state: ExmState): string | null {
  if (state.sessionLoading || state.sessionError || (state.sessionId && state.selectedSession?.id !== state.sessionId)) return null;
  return JSON.stringify([state.sessionSelectionRevision, state.sessionId, state.selectedSession?.workspace ?? null]);
}

export function createConnectionReadGuard() {
  return createOperationRequestGuard(() => {
    const state = useExm.getState();
    return {
      instance: location.origin,
      project: state.selectedSession?.workspace ?? null,
      projectGeneration: state.sessionSelectionRevision,
      target: connectionViewKey(state),
      targetGeneration: state.sessionSelectionRevision,
    };
  });
}
