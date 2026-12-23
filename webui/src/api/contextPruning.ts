import { req } from "./core";
import { createContextPruningApi } from "../../../client/src/api/contextPruning";
export const contextPruningApi = createContextPruningApi(req);
