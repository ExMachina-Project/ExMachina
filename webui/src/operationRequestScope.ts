/**
 * Request freshness for data derived from the UI operation default.
 * Resource-bound requests should use their own resource identity instead of
 * setting `targetSensitive`; changing the sidebar must not detach a live view.
 */
export interface OperationRequestScope {
  instance: string;
  project: string | null;
  target: string | null;
  targetGeneration: number;
}

export interface OperationRequestTicket extends OperationRequestScope {
  requestGeneration: number;
  targetSensitive: boolean;
}

export interface OperationRequestGuard {
  begin(options?: { targetSensitive?: boolean }): OperationRequestTicket;
  isCurrent(ticket: OperationRequestTicket): boolean;
  invalidate(): void;
}

/** Latest-request and scope guard for one logical request lane. */
export function createOperationRequestGuard(readScope: () => OperationRequestScope): OperationRequestGuard {
  let requestGeneration = 0;

  return {
    begin(options = {}) {
      return {
        ...readScope(),
        requestGeneration: ++requestGeneration,
        targetSensitive: options.targetSensitive ?? true,
      };
    },
    isCurrent(ticket) {
      const current = readScope();
      return ticket.requestGeneration === requestGeneration
        && ticket.instance === current.instance
        && ticket.project === current.project
        && (!ticket.targetSensitive || (
          ticket.target === current.target
          && ticket.targetGeneration === current.targetGeneration
        ));
    },
    invalidate() {
      requestGeneration += 1;
    },
  };
}
