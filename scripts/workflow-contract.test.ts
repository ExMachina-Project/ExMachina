import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import type { RequestJson } from "../client/src/api/core";
import { parseWorkflowRelation, readWorkflow, WorkflowContractError } from "../client/src/api/workflows";
import { workflowFixture } from "./fixtures/workflows";

test("workflow uses the original nested plan view and accepts omitted false autoContinue", () => {
  const fixture = workflowFixture();
  assert.deepEqual(parseWorkflowRelation(fixture, "a"), fixture);
  assert.equal(parseWorkflowRelation(fixture, "a").plan.mode, "plan");
  assert.equal(parseWorkflowRelation(fixture, "a").goal?.autoContinue, undefined);
  const empty = { sessionId: "a", goal: null, spec: null, plan: { mode: "execute", items: [], count: 0 }, todoPresent: false };
  assert.deepEqual(parseWorkflowRelation(empty, "a"), empty);
  for (const args of [null, [], ["value"], true, 7, "value"]) {
    const value = workflowFixture();
    value.plan.items[0].args = args;
    assert.deepEqual(parseWorkflowRelation(value, "a"), value);
  }
});

test("workflow rejects another session, old flat fields and incomplete states", () => {
  for (const invalid of [null, [], {}, { ...workflowFixture(), sessionId: "other" },
    { goal: null, spec: null, planMode: true, planItems: 1, todoPresent: false },
    { ...workflowFixture(), plan: { mode: "plan", items: [], count: 1 } },
    { ...workflowFixture(), goal: { ...workflowFixture().goal, status: "succeeded" } },
    { ...workflowFixture(), goal: { ...workflowFixture().goal, autoContinue: "false" } },
    { ...workflowFixture(), goal: { ...workflowFixture().goal, revision: 0 } },
    { ...workflowFixture(), spec: { ...workflowFixture().spec, redacted: undefined } },
    { ...workflowFixture(), plan: { ...workflowFixture().plan, items: [workflowFixture().plan.items[0], workflowFixture().plan.items[0]], count: 2 } },
  ]) assert.throws(() => parseWorkflowRelation(invalid, "a"), WorkflowContractError);
});

test("workflow read validates one response and does not replay or use another endpoint", async () => {
  const calls: string[] = [];
  const request: RequestJson = async <T>(path: string, init?: RequestInit): Promise<T> => {
    calls.push(path); assert.equal(init?.method, undefined); return workflowFixture("other") as T;
  };
  await assert.rejects(readWorkflow(request, "a/path"), WorkflowContractError);
  assert.deepEqual(calls, ["/sessions/a%2Fpath/workflow"]);
});

const option = process.argv.indexOf("--openapi");
if (option >= 0) {
  test("client parses the same Core-produced workflow examples as the OpenAPI validator", () => {
    assert.ok(process.argv[option + 1], "--openapi requires an exported document");
    const doc = JSON.parse(readFileSync(process.argv[option + 1], "utf8")) as {
      components: { schemas: { WorkflowView: { examples: unknown[] } } };
    };
    const examples = doc.components.schemas.WorkflowView.examples;
    assert.ok(examples.length > 0);
    for (const value of examples) {
      const session = (value as { sessionId: string }).sessionId;
      const parsed = parseWorkflowRelation(value, session);
      assert.deepEqual(parsed, value);
      assert.throws(() => parseWorkflowRelation(value, session + "-wrong"), WorkflowContractError);
    }
  });
}
