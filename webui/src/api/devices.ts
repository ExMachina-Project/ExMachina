import { createDevicesApi } from "../../../client/src/api/devices";
import { req } from "./core";
export const devicesApi = createDevicesApi(req);
export * from "../../../client/src/api/devices";
