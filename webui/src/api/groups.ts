import { req } from "./core";
import { createGroupsApi } from "../../../client/src/api/groups";
import type { AgentDefinition } from "../types";
import { operationBinding, targetQuery } from "../operationState";
export const apiGroups = { ...createGroupsApi(req),
  agents: (target?: string) => (target ?? operationBinding()) == null ? Promise.resolve([] as AgentDefinition[]) : req<AgentDefinition[]>(targetQuery("/agents", target ?? operationBinding())),
};
