import { req } from "./core";
import { createInstructionsApi } from "../../../client/src/api/instructions";
export const instructionsApi = createInstructionsApi(req);
