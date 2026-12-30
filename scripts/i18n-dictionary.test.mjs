import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import { dictionaryKeys } from "./i18n-dictionary.mjs";

function fixture(run) {
  const root = mkdtempSync("/tmp/opencode/i18n-dictionary-"); mkdirSync(join(root, "langs"));
  const write = (name, text) => writeFileSync(join(root, name), text);
  try { run(root, write); } finally { rmSync(root, { recursive: true }); }
}
test("actual named spreads include all same-line keys without borrowing the other language", () => fixture((root, write) => {
  write("shared.ts", 'export const zh = {"shared.a":"甲", "shared.b":"乙", "zh.only":"中"} as const; export const en = {"shared.a":"a", "shared.b":"b"} satisfies Record<string,string>;');
  write("langs/zh.ts", 'import {zh as shared} from "../shared"; export const zh = {...shared, "local.key":"本地"};');
  write("langs/en.ts", 'import type {Dict} from "../core"; import {en as shared} from "../shared"; export const en: Partial<Dict> = {...shared, "local.key":"local"};');
  const zh = dictionaryKeys(join(root, "langs/zh.ts"), "zh", root), en = dictionaryKeys(join(root, "langs/en.ts"), "en", root);
  assert.deepEqual([...zh].sort(), ["local.key", "shared.a", "shared.b", "zh.only"]);
  assert.deepEqual([...en].sort(), ["local.key", "shared.a", "shared.b"]);
  assert.deepEqual([...zh].filter((key) => !en.has(key)), ["zh.only"], "A real missing English entry still fails parity");
  assert.equal(zh.has("missing.real"), false, "Unknown keys never become present merely because a spread exists");
}));
test("cycles, dynamic factories, computed keys, invalid syntax and outside imports fail closed", () => fixture((root, write) => {
  for (const text of ['export const zh = makeDict();', 'export const zh = {...unknown};', 'export const zh = {["dynamic.key"]:"no"};',
    'export const zh = {"dynamic.value": expression};', 'export const zh = {...zh};', 'export const zh = {']) {
    write("langs/zh.ts", text); assert.throws(() => dictionaryKeys(join(root, "langs/zh.ts"), "zh", root), text);
  }
  write("langs/zh.ts", 'import {outside} from "../../outside"; export const zh = {...outside};');
  assert.throws(() => dictionaryKeys(join(root, "langs/zh.ts"), "zh", root), /越界/);
}));
