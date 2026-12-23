//! Skill listing and management APIs.

import { req } from "./core";
import type {
  DeletedSkill,
  SkillDef,
  SkillContentUpdate,
  SkillRollbackReceipt,
  SkillVersionsResponse,
} from "./core";
export const apiSkills = {
  skills: () => req<SkillDef[]>("/skills"),

  createSkill: (body: {
    id: string;
    name: string;
    description?: string;
    triggers?: string[];
    instructions: string;
    agents?: string[];
    requiredTools?: string[];
    dependencies?: string[];
  }) => req<SkillDef>("/skills", { method: "POST", body: JSON.stringify(body) }),

  updateSkill: (id: string, body: SkillContentUpdate) =>
    req<SkillDef>(`/skills/${encodeURIComponent(id)}`, { method: "PUT", body: JSON.stringify(body) }),

  /** 原文保留visibility/来源/依赖；只支持显式本地文本，不隐式抓取远端。 */
  importSkill: (content: string) => req<SkillDef>("/skills/import", { method: "POST", body: JSON.stringify({ content }) }),
  exportSkill: (id: string) => req<string>(`/skills/${encodeURIComponent(id)}/export`, undefined, "text"),

  deleteSkill: (id: string) => req<{ ok: boolean }>(`/skills/${encodeURIComponent(id)}`, { method: "DELETE" }),

  // ---------------- 版本链（capability-parity 6.5）----------------
  // 与 CLI（exm skill versions/rollback）、面板（/skills versions…）共用同一版本事实源。

  /** 版本历史（旧 → 新）。已删除的技能：current=null、deleted=true。 */
  skillVersions: (id: string) => req<SkillVersionsResponse>(`/skills/${encodeURIComponent(id)}/versions`),

  /** 已删除（历史保留）的技能，删除时间倒序——「回滚恢复」入口的清单。 */
  deletedSkills: () => req<{ skills: DeletedSkill[] }>("/skills/deleted"),

  /** 回滚到历史版本：以旧内容写新版本行（经同一校验，审计链不断）。 */
  rollbackSkill: (id: string, toVersion: number) =>
    req<SkillRollbackReceipt>(`/skills/${encodeURIComponent(id)}/rollback`, {
      method: "POST",
      body: JSON.stringify({ toVersion }),
    }),

  // ---------------- 插件系统（/api/plugins）,
};
