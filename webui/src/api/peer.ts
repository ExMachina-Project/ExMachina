import { req } from "./core";
import { createPeerApi } from "../../../client/src/api/peer";
export const peerApi = createPeerApi(req);
