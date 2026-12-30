import { createMediaApi } from "../../../client/src/api/media";
import { req, authHeaders, serverBase } from "./core";
export const mediaApi = createMediaApi(req, (path, init) => {
  const headers = new Headers(init.headers);
  Object.entries(authHeaders()).forEach(([key, value]) => headers.set(key, value));
  return fetch(`${serverBase()}/api${path}`, { ...init, headers, credentials: "omit", redirect: "error" });
});
export * from "../../../client/src/api/media";
