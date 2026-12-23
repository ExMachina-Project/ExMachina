import assert from "node:assert/strict";

/** Authentication of the isolated fixture is not a business action. No auth namespace wildcard. */
export function nonAuthenticationWrites<T extends { path: string; method: string; body: unknown }>(requests: readonly T[]): T[] {
  return requests.filter((request) => {
    if (request.method === "GET" || request.method === "HEAD") return false;
    if (request.method === "POST" && request.path === "/auth/verify") {
      assert.deepEqual(request.body, { key: "fixture" }, "Only the exact synthetic fixture login may be excluded from the no-business-write oracle");
      return false;
    }
    return true;
  });
}
