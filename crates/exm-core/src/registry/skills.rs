//! registry/skills.rs —— 技能域（codebase-refactor 6.1 拆分）：技能包 CRUD/
//! SKILL.md 解析导入导出、使用统计、协议层（protocol/*.md frontmatter 驱动）。
//! 技能存储共用目录；模型读取与注入另按冻结的学习来源范围裁剪。

use super::*;

pub(super) const MAX_SKILL_FILE_BYTES: usize = 512 * 1024;
const MAX_SKILL_HISTORY_BYTES: usize = 8 * 1024 * 1024;
const MAX_SKILL_HISTORY_VERSIONS: usize = 1024;

impl LocalRegistry {
    // ---------------- 技能包（激活组，docs/10） ----------------

    /// 技能版本目录：`entities/skills/`；存储共用，读取必须另核技能的冻结visibility。
    /// 历史路径是项目根 `skills/`（重组遗留）：存在旧目录且无新目录时自动迁移，
    /// 旧目录与新目录并存时新目录优先（旧目录只读兼容）。
    pub(super) fn skills_dir(&self) -> anyhow::Result<PathBuf> {
        let parent = self
            .dir
            .parent()
            .unwrap_or(self.dir.as_path())
            .to_path_buf();
        let new = parent.join("entities").join("skills");
        let old = parent.join("skills");
        // 只有确切不存在才能考虑旧目录；损坏、权限错误或符号链接不能触发回退。
        if !matches!(std::fs::symlink_metadata(&new), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(new);
        }
        if !matches!(std::fs::symlink_metadata(&old), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            // 整个目录一并移动；同步失败不退回旧目录形成双源，也不把可能已移动伪报成功。
            anyhow::ensure!(cfg!(unix), "当前平台缺少耐久技能目录迁移后端");
            check_skill_file_target(&old)?;
            check_skill_file_target(&new)?;
            anyhow::ensure!(
                std::fs::symlink_metadata(&old)?.is_dir(),
                "旧技能来源不是常规目录；不迁移"
            );
            std::fs::create_dir_all(parent.join("entities"))?;
            let coordination = self.skill_write_lock()?;
            coordination.commit(|| {
                std::fs::rename(&old, &new)?;
                #[cfg(test)]
                coordination
                    .barrier(super::skill_commit::SkillCommitBarrier::AfterDirectoryMove)?;
                coordination.sync_directory(&parent.join("entities"))
            })?;
            return Ok(new);
        }
        Ok(new)
    }

    /// 装载治理面的技能包（SKILL.md 优先 + 旧 `*.json` 兼容读）；不是模型可见清单。
    /// 同 id 同时存在 SKILL.md 与 json 时 SKILL.md 优先（json 视为待迁移旧档）。
    pub fn load_skills(&self) -> anyhow::Result<Vec<crate::types::SkillDef>> {
        let coordination = self.skill_write_lock()?;
        let _write = coordination.lock();
        coordination.ensure_available()?;
        self.load_skills_from(Some(self.skills_dir()?))
    }

    /// 命令目录查询不得触发旧技能目录迁移，也不更新使用统计。
    pub fn load_skills_readonly(&self) -> anyhow::Result<Vec<crate::types::SkillDef>> {
        Ok(self.load_skills_readonly_diagnostics()?.0)
    }

    /// 只读技能查询的逐文件诊断：坏技能不会隐藏同目录的有效技能。
    /// 诊断只包含路径和原因，不回显技能正文。
    pub fn load_skills_readonly_diagnostics(
        &self,
    ) -> anyhow::Result<(Vec<crate::types::SkillDef>, Vec<String>)> {
        let coordination = self.skill_write_lock()?;
        let _read = coordination.lock();
        coordination.ensure_available()?;
        self.load_skills_from_report(Some(self.skills_dir_readonly()))
    }

    fn skills_dir_readonly(&self) -> PathBuf {
        let root = self.dir.parent().unwrap_or(&self.dir);
        let current = root.join("entities/skills");
        let legacy = root.join("skills");
        if !matches!(std::fs::symlink_metadata(&current),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            current
        } else {
            match std::fs::symlink_metadata(&legacy) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => current,
                _ => legacy,
            }
        }
    }

    fn load_skills_from(
        &self,
        dir: Option<PathBuf>,
    ) -> anyhow::Result<Vec<crate::types::SkillDef>> {
        Ok(self.load_skills_from_report(dir)?.0)
    }

    fn load_skills_from_report(
        &self,
        dir: Option<PathBuf>,
    ) -> anyhow::Result<(Vec<crate::types::SkillDef>, Vec<String>)> {
        let Some(dir) = dir else {
            return Ok((vec![], vec![]));
        };
        check_skill_file_target(&dir)?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((vec![], vec![]))
            }
            Err(error) => return Err(error.into()),
        };
        // 两类来源：skills/<id>/SKILL.md（新标准）与 skills/<id>.json（旧格式兼容）
        let mut slots: Vec<(String, PathBuf)> = Vec::new();
        let mut json: Vec<PathBuf> = Vec::new();
        let mut md_ids = std::collections::HashSet::<String>::new();
        for entry in entries {
            let entry = entry?;
            let p = entry.path();
            if p.extension().map(|x| x == "json").unwrap_or(false) {
                json.push(p);
            } else {
                let id = entry.file_name().to_string_lossy().into_owned();
                if Self::validate_skill_id(&id).is_err() {
                    continue;
                }
                // 普通文件、坏目录、符号链接也占住标准槽，不能绕过写入口而复活旧JSON。
                md_ids.insert(id.clone());
                slots.push((id, p));
            }
        }
        slots.sort();
        json.sort();
        let mut out: Vec<crate::types::SkillDef> = Vec::new();
        let mut diagnostics = Vec::new();
        for (id, path) in slots {
            // 只读也核完整历史和删除证明；坏旧版不让当前正文通过另一读面继续生效。
            let result = (|| -> anyhow::Result<Option<crate::types::SkillDef>> {
                let current = read_current_skill(&dir, &id)?;
                read_skill_history_at(&dir, &id, current.as_ref(), false)?;
                Ok(current)
            })();
            match result {
                Ok(Some(skill)) => out.push(skill),
                Ok(None) => (),
                Err(error) => {
                    diagnostics.push(format!("{}：状态或历史校验失败（{error}）", path.display()))
                }
            }
        }
        for f in json {
            let Some(id) = f.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            if md_ids.contains(id) {
                continue;
            }
            let raw = match read_skill_file(&f) {
                Ok(raw) => raw,
                Err(error) => {
                    diagnostics.push(format!("{}：读取失败（{error}）", f.display()));
                    continue;
                }
            };
            let s: crate::types::SkillDef = match serde_json::from_str(&raw) {
                Ok(skill) => skill,
                Err(error) => {
                    diagnostics.push(format!("{}：校验失败（{error}）", f.display()));
                    continue;
                }
            };
            if s.id != id || Self::validate_skill_id(&s.id).is_err() {
                diagnostics.push(format!("{}：技能存储身份不符", f.display()));
                continue;
            }
            if let Err(error) = read_skill_history_at(&dir, id, Some(&s), false) {
                diagnostics.push(format!("{}：历史校验失败（{error}）", f.display()));
                continue;
            }
            out.push(s);
        }
        // 运行期统计（侧车聚合；SKILL.md 保持纯内容，统计不污染可分享的技能文件）
        let usage = Self::skill_usage_map_at(&dir.join(".usage.jsonl"));
        for s in out.iter_mut() {
            if s.source.trim().is_empty() {
                s.source = "manual".into();
            }
            if let Some((count, success, last)) = usage.get(&s.id) {
                s.use_count = *count;
                s.success_count = *success;
                s.last_used_at = last.clone();
            }
        }
        Ok((out, diagnostics))
    }

    fn skill_usage_path(&self) -> Option<PathBuf> {
        Some(self.skills_dir_readonly().join(".usage.jsonl"))
    }

    /// 聚合使用统计：id → (使用次数, 成功次数, 最近使用时间)。
    /// 侧车按追加写，读时按行聚合——避免每次使用都重写 SKILL.md（手工编辑零冲突）。
    fn skill_usage_map(&self) -> std::collections::HashMap<String, (u64, u64, String)> {
        let Some(path) = self.skill_usage_path() else {
            return Default::default();
        };
        Self::skill_usage_map_at(&path)
    }

    fn skill_usage_map_at(path: &Path) -> std::collections::HashMap<String, (u64, u64, String)> {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Default::default();
        };
        let mut map: std::collections::HashMap<String, (u64, u64, String)> = Default::default();
        for line in raw.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let Some(id) = v.get("id").and_then(|x| x.as_str()) else {
                continue;
            };
            let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
            // 兼容两种行：逐次事件（无 count）与压缩后的聚合行（count/success）
            let count = v.get("count").and_then(|x| x.as_u64()).unwrap_or(1);
            let success = v
                .get("success")
                .and_then(|x| x.as_u64())
                .unwrap_or_else(|| u64::from(ok));
            let at = v
                .get("at")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string();
            let e = map.entry(id.to_string()).or_insert((0, 0, String::new()));
            e.0 += count;
            e.1 += success;
            if !at.is_empty() {
                e.2 = at;
            }
        }
        map
    }

    /// 记录一次技能使用（注入派发即计一次；节点完成/受阻回填成功标记）。
    /// 写失败静默（统计是增强面，不阻塞任务主链）。
    pub fn record_skill_use(&self, id: &str, ok: bool) {
        let Ok(coordination) = self.skill_write_lock() else {
            return;
        };
        let _write = coordination.lock();
        if coordination.ensure_available().is_err() {
            return;
        }
        let Some(path) = self.skill_usage_path() else {
            return;
        };
        let line = serde_json::json!({
            "id": id,
            "at": crate::types::now_iso(),
            "ok": ok,
        });
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
        // 侧车封顶：超过 256KB 即聚合为「每技能一行」，避免长期运行无限增长
        if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 256 * 1024 {
            self.compact_skill_usage(&path);
        }
    }

    /// 把逐次事件压缩为每技能一行（count/success/at），统计口径不变、文件有界。
    fn compact_skill_usage(&self, path: &Path) {
        let map = self.skill_usage_map();
        let mut ids: Vec<&String> = map.keys().collect();
        ids.sort();
        let body = ids
            .into_iter()
            .map(|id| {
                let (count, success, last) = &map[id];
                serde_json::json!({
                    "id": id,
                    "count": count,
                    "success": success,
                    "at": last,
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let _ = std::fs::write(path, format!("{body}\n"));
    }

    /// 删除某技能的使用统计（技能删除时一并清理，避免同名重建继承旧统计）
    pub(super) fn remove_skill_usage(&self, id: &str) {
        let Some(path) = self.skill_usage_path() else {
            return;
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return;
        };
        let keep: Vec<&str> = raw
            .lines()
            .filter(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .and_then(|v| v.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
                    .as_deref()
                    != Some(id)
            })
            .collect();
        let _ = std::fs::write(path, keep.join("\n") + "\n");
    }

    /// 导出单个技能为 SKILL.md 原文（可分享/迁移；不含运行期统计）
    pub fn export_skill_md(&self, id: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .load_skills()?
            .into_iter()
            .find(|s| s.id == id)
            .map(|s| render_skill_md(&s)))
    }

    /// 只解析不落盘（模型侧 import 入候选前的结构校验）。
    pub fn import_skill_md_dry_run(&self, raw: &str) -> anyhow::Result<crate::types::SkillDef> {
        let mut skill = parse_skill_md(raw)
            .map_err(|e| anyhow::anyhow!("SKILL.md 解析失败：{e}"))?
            .ok_or_else(|| anyhow::anyhow!("缺少 YAML frontmatter（需以 --- 开头）"))?;
        if skill.source.trim().is_empty() {
            skill.source = "import".into();
        }
        if skill.created_at.trim().is_empty() {
            skill.created_at = crate::types::now_iso();
        }
        Ok(skill)
    }

    /// 从 SKILL.md 原文导入技能（标准 frontmatter + Markdown 正文）。
    /// 来源标记 import；同 id 覆盖（与 write_skill 一致）。
    pub fn import_skill_md(&self, raw: &str) -> anyhow::Result<crate::types::SkillDef> {
        let mut skill = parse_skill_md(raw)
            .map_err(|e| anyhow::anyhow!("SKILL.md 解析失败：{e}"))?
            .ok_or_else(|| anyhow::anyhow!("缺少 YAML frontmatter（需以 --- 开头）"))?;
        if skill.source.trim().is_empty() {
            skill.source = "import".into();
        }
        if skill.created_at.trim().is_empty() {
            skill.created_at = crate::types::now_iso();
        }
        self.write_skill_versioned(&skill)
    }

    /// 兼容旧调用者；同样经过唯一版本链，不允许原生入口降版本或抹除范围历史。
    pub fn write_skill(&self, skill: &crate::types::SkillDef) -> anyhow::Result<()> {
        self.write_skill_versioned(skill).map(|_| ())
    }

    // ---------------- 版本化写入（capability-parity 6.5，spec: agent-learning-loop） ----------------

    /// 校验新版本内容（格式/大小/敏感信息/范围）：拒绝时旧版本保持不变，
    /// 不留半成品。全部通过才可进入版本化写入。
    pub fn validate_skill_update(skill: &crate::types::SkillDef) -> Result<(), String> {
        Self::validate_skill_id(skill.id.trim()).map_err(|error| error.to_string())?;
        let id = skill.id.trim();
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!("非法技能 id: {id}（仅允许字母/数字/-/_）"));
        }
        if skill.name.trim().is_empty() {
            return Err("name 不能为空".into());
        }
        if skill.instructions.trim().is_empty() {
            return Err("instructions 不能为空".into());
        }
        if skill.instructions.chars().count() > 30_000 {
            return Err("instructions 超过 30000 字符上限".into());
        }
        // 自定义frontmatter解析器不允许字段通过换行伪造source/visibility等元数据。
        if [
            &skill.name,
            &skill.description,
            &skill.source,
            &skill.created_at,
            &skill.updated_at,
        ]
        .into_iter()
        .chain(skill.triggers.iter())
        .chain(skill.agents.iter())
        .chain(skill.required_tools.iter())
        .chain(skill.dependencies.iter())
        .any(|field| field.contains(['\r', '\n']))
        {
            return Err("技能元数据不得含换行".into());
        }
        if let Some(crate::types::SkillVisibility::Scoped(binding)) = &skill.visibility {
            if binding.version != 1
                || binding.source_session.is_empty()
                || binding.source_created_at.is_empty()
                || binding
                    .source_generation
                    .as_ref()
                    .is_some_and(|generation| {
                        generation.len() != 64
                            || !generation
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
                    })
                || binding.domain.len() != 64
                || !binding.domain.bytes().all(|ch| ch.is_ascii_hexdigit())
            {
                return Err("技能私域范围不完整或版本不支持".into());
            }
            if let Some(agent) = &binding.agent {
                if agent.version != 1
                    || agent.identifier.trim().is_empty()
                    || agent.definition.len() != 64
                    || !agent
                        .definition
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit())
                    || uuid::Uuid::parse_str(&agent.registration).is_err()
                    || agent
                        .group_created_at
                        .as_deref()
                        .is_some_and(|at| at.trim().is_empty())
                    || skill.agents.len() != 1
                    || skill.agents[0] != agent.identifier
                {
                    return Err("技能适用个体与冻结登记范围不符".into());
                }
            } else if !skill.agents.is_empty() {
                return Err("个体技能缺少提交时冻结的登记范围".into());
            }
        }
        if crate::learning_candidates::is_sensitive_content(&skill.instructions)
            || crate::learning_candidates::is_sensitive_content(&skill.name)
        {
            return Err("内容含敏感信息形态（密钥/令牌/密码）——默认拒绝".into());
        }
        if render_skill_md(skill).len() > MAX_SKILL_FILE_BYTES {
            return Err("技能元数据与正文合计超过完整读取上限".into());
        }
        Ok(())
    }

    fn skill_write_lock(
        &self,
    ) -> anyhow::Result<std::sync::Arc<super::skill_commit::SkillCoordination>> {
        super::skill_commit::coordination(self.dir.parent().unwrap_or(self.dir.as_path()))
    }

    /// 同id不得从另一个私域接管，也不能因删除后重建丢失范围；回滚同样经过此检查。
    fn check_skill_visibility_at(
        &self,
        dir: &Path,
        id: &str,
        next: &crate::types::SkillDef,
    ) -> anyhow::Result<Option<crate::types::SkillDef>> {
        let current = read_current_skill(dir, id)?;
        let mut history = read_skill_history_at(dir, id, current.as_ref(), true)?;
        let previous = current.or_else(|| history.pop());
        if let Some(previous) = previous.as_ref() {
            anyhow::ensure!(
                same_skill_scope(previous, next),
                "目标技能范围冲突；不覆盖、探测或扩散另一范围的技能，请使用新的稳定id"
            );
        } else {
            anyhow::ensure!(
                !dir.join(id).join(".deleted").try_exists()?,
                "已删除技能缺少范围历史；不猜测重建"
            );
        }
        Ok(previous)
    }

    /// 版本化写入：校验通过后先归档当前版本到 `<id>/.history/v<N>.md`，再写
    /// 新版本（version+1、updatedAt=now）。旧版本在历史目录保持可回滚。
    /// 校验失败返回 Err——原技能不变（受控写入红线）。
    pub fn write_skill_versioned(
        &self,
        skill: &crate::types::SkillDef,
    ) -> anyhow::Result<crate::types::SkillDef> {
        self.write_skill_versioned_checked(skill, &|| Ok(()))
    }

    pub(crate) fn write_skill_versioned_checked(
        &self,
        skill: &crate::types::SkillDef,
        check: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<crate::types::SkillDef> {
        Self::validate_skill_update(skill).map_err(|e| anyhow::anyhow!("技能更新被拒：{e}"))?;
        // 版本读取/归档/写入共享同一根锁；另一候选或直接治理不能同时写出同版本。
        let coordination = self.skill_write_lock()?;
        let _write = coordination.lock();
        coordination.ensure_available()?;
        self.commit_skill_versioned(skill, check, &coordination)
    }

    /// 编辑只修改内容字段；从同锁内的原定义续接，防止客户端丢失/重建私域与依赖元数据。
    pub fn update_skill_content(
        &self,
        id: &str,
        update: &crate::types::SkillContentUpdate,
    ) -> anyhow::Result<crate::types::SkillDef> {
        Self::validate_skill_id(id)?;
        let coordination = self.skill_write_lock()?;
        let _write = coordination.lock();
        coordination.ensure_available()?;
        let dir = self.skills_dir()?;
        let mut next = read_current_skill(&dir, id)?.ok_or(SkillVersionConflict)?;
        if next.version != update.expected_version {
            return Err(anyhow::Error::new(SkillVersionConflict));
        }
        next.name = update.name.trim().to_string();
        next.instructions = update.instructions.trim().to_string();
        if let Some(value) = &update.description {
            next.description = value.clone();
        }
        if let Some(value) = &update.triggers {
            next.triggers = value.clone();
        }
        if let Some(value) = &update.agents {
            next.agents = value.clone();
        }
        if let Some(value) = &update.required_tools {
            next.required_tools = value.clone();
        }
        if let Some(value) = &update.dependencies {
            next.dependencies = value.clone();
        }
        Self::validate_skill_update(&next).map_err(anyhow::Error::msg)?;
        self.commit_skill_versioned(&next, &|| Ok(()), &coordination)
    }

    /// 调用者持skill_write_lock；不得嵌套进入公开写入入口。
    fn commit_skill_versioned(
        &self,
        skill: &crate::types::SkillDef,
        check: &dyn Fn() -> anyhow::Result<()>,
        coordination: &super::skill_commit::SkillCoordination,
    ) -> anyhow::Result<crate::types::SkillDef> {
        coordination.ensure_available()?;
        anyhow::ensure!(cfg!(unix), "当前平台缺少耐久技能版本提交后端");
        check()?;
        let dir = self.skills_dir()?;
        let id = skill.id.trim().to_string();
        let previous = self.check_skill_visibility_at(&dir, &id, skill)?;
        let current = read_current_skill(&dir, &id)?;
        let mut next = skill.clone();
        next.id = id;
        if next.source.trim().is_empty() {
            next.source = current
                .as_ref()
                .map(|s| s.source.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "manual".into());
        }
        next.created_at = previous
            .as_ref()
            .map(|s| s.created_at.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(crate::types::now_iso);
        next.version = previous
            .as_ref()
            .map(|s| s.version)
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("技能版本已达上限"))?;
        next.updated_at = crate::types::now_iso();
        Self::validate_skill_update(&next).map_err(anyhow::Error::msg)?;
        // 清理目标的类型/路径问题是已知拒绝，不能先归档和发布新正文后才发现。
        check_skill_removable(&dir.join(format!("{}.json", next.id)))?;
        check_skill_removable(&dir.join(&next.id).join(".deleted"))?;
        check()?;
        // 先把有效旧JSON原样发布为标准基线；否则创建空.history就会遮住旧来源，
        // 最终核权拒绝后连旧技能也不可读，后续写入更不能安全地回退旧JSON。
        if let Some(old) = current.as_ref() {
            if matches!(std::fs::symlink_metadata(dir.join(&next.id)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            {
                coordination.publish_legacy_baseline(&dir, old, check)?;
            }
        }
        let mut empty_slot =
            super::skill_commit::EmptySlotGuard::new(dir.join(&next.id), coordination)?;
        // 历史已完整核验；删除后重建续接最后版本，不按当前文件缺失重置到v1。
        check_skill_file_target(&dir.join(&next.id).join(".history"))?;
        std::fs::create_dir_all(dir.join(&next.id).join(".history"))?;
        if let Some(old) = current.as_ref() {
            let hist = dir.join(&next.id).join(".history");
            std::fs::create_dir_all(&hist)?;
            coordination.archive(
                &hist.join(format!("v{}.md", old.version)),
                &render_skill_md(old),
            )?;
        }
        std::fs::create_dir_all(dir.join(&next.id))?;
        check()?;
        coordination.publish(
            &dir.join(&next.id).join("SKILL.md"),
            &render_skill_md(&next),
            check,
            || {
                // 标记不是可见性证据；只在正文提交后清理，清理失败不能吞成成功。
                remove_skill_file_if_present(&dir.join(&next.id).join(".deleted"))?;
                remove_skill_file_if_present(&dir.join(format!("{}.json", next.id)))?;
                coordination.sync_directory(&dir.join(&next.id))
            },
        )?;
        empty_slot.keep();
        Ok(next)
    }

    /// 技能是否处于「已删除但历史保留」状态（有删除标记、无 SKILL.md）。
    pub fn skill_is_deleted(&self, id: &str) -> anyhow::Result<bool> {
        Ok(self.skill_history_snapshot(id)?.2)
    }

    /// 已删除（历史保留、可回滚恢复）的技能清单，最近删除的在前。
    /// 删除标记内容 = 删除时间（ISO）；存在但无法完整读取时返回错误，不猜测空时间。
    /// 与 [`Self::skill_is_deleted`] 同一判据——治理面据此提供「回滚恢复」入口
    /// （否则技能从列表消失后用户无处可点）。
    pub fn list_deleted_skills(&self) -> anyhow::Result<Vec<DeletedSkill>> {
        let coordination = self.skill_write_lock()?;
        let _write = coordination.lock();
        coordination.ensure_available()?;
        let dir = self.skills_dir()?;
        let mut out: Vec<DeletedSkill> = Vec::new();
        check_skill_file_target(&dir)?;
        // 只有确切缺失才表示新工作区的空清单；目录损坏、权限错误不能伪报为空。
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if Self::validate_skill_id(&id).is_err() {
                continue;
            }
            let skill_dir = entry.path();
            check_skill_file_target(&skill_dir)?;
            anyhow::ensure!(
                entry.file_type()?.is_dir(),
                "标准技能槽不是常规目录；不猜测删除状态"
            );
            let Some(deleted_at) = read_skill_deleted_at(&skill_dir.join(".deleted"))? else {
                continue;
            };
            anyhow::ensure!(
                read_current_skill(&dir, &id)?.is_none(),
                "技能删除状态不一致"
            );
            read_skill_history_at(&dir, &id, None, false)?;
            out.push(DeletedSkill { id, deleted_at });
        }
        // id 作平局裁决：顺序确定，不随目录迭代序漂移
        out.sort_by(|a, b| {
            b.deleted_at
                .cmp(&a.deleted_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    /// 版本历史（旧→新）：`<id>/.history/vN.md` 清单 + 当前版本。
    /// 技能被删除后历史仍可列出（末尾无「当前版本」行）——删除是可审计、可恢复的状态，
    /// 不是抹除。
    pub fn skill_history(&self, id: &str) -> anyhow::Result<Vec<(u64, String)>> {
        Ok(self
            .skill_history_detailed(id)?
            .into_iter()
            .map(|r| (r.version, r.name))
            .collect())
    }

    /// 技能版本历史（旧 → 新），每行带该版本的完整定义。
    /// 归档文件 `v{v}.md` 本就是完整的 SKILL.md——`skill_history` 此前每个版本都
    /// 读取并解析了它，只留下 name。治理面要让用户看得出「这一版写了什么」才谈得上
    /// 选回滚目标，所以这里把解析结果原样交出去（不增加 I/O）。
    /// 末行是当前生效版本（技能已删除时没有末行）。
    pub fn skill_history_detailed(&self, id: &str) -> anyhow::Result<Vec<SkillHistoryRow>> {
        Ok(self.skill_history_snapshot(id)?.0)
    }

    /// 同锁读回版本、当前版本与删除状态，避免两次HTTP读之间的删除/重建拼出虚假生效态。
    pub fn skill_history_snapshot(
        &self,
        id: &str,
    ) -> anyhow::Result<(Vec<SkillHistoryRow>, Option<u64>, bool)> {
        Self::validate_skill_id(id)?;
        let coordination = self.skill_write_lock()?;
        let _write = coordination.lock();
        coordination.ensure_available()?;
        let dir = self.skills_dir()?;
        let current = read_current_skill(&dir, id)?;
        let mut out = read_skill_history_at(&dir, id, current.as_ref(), false)?
            .into_iter()
            .filter(|definition| {
                current
                    .as_ref()
                    .is_none_or(|current| definition.version != current.version)
            })
            .map(SkillHistoryRow::from)
            .collect::<Vec<_>>();
        let version = current.as_ref().map(|skill| skill.version);
        let deleted =
            current.is_none() && read_skill_deleted_at(&dir.join(id).join(".deleted"))?.is_some();
        if let Some(cur) = current {
            out.push(cur.into());
        }
        Ok((out, version, deleted))
    }

    /// 回滚到历史版本：历史版本经同一校验后成为新版本行（version 继续
    /// 单调递增——回滚不是倒退版本号，是「以旧内容写新版本」，审计链不断）。
    pub fn rollback_skill(
        &self,
        id: &str,
        to_version: u64,
    ) -> anyhow::Result<crate::types::SkillDef> {
        Self::validate_skill_id(id)?;
        let coordination = self.skill_write_lock()?;
        let read = coordination.lock();
        coordination.ensure_available()?;
        let dir = self.skills_dir()?;
        let hist_path = dir
            .join(id)
            .join(".history")
            .join(format!("v{to_version}.md"));
        let raw = read_skill_file(&hist_path)
            .map_err(|_| anyhow::anyhow!("历史版本不存在：{id} v{to_version}"))?;
        let old = parse_skill_md(&raw)
            .map_err(|e| anyhow::anyhow!("历史版本解析失败：{e}"))?
            .ok_or_else(|| anyhow::anyhow!("历史版本缺少 frontmatter"))?;
        anyhow::ensure!(
            old.id == id && old.version == to_version,
            "历史技能身份或版本不符"
        );
        drop(read); // 后续进入同一版本写锁并重新核验完整当前链；不嵌套重入。
        self.write_skill_versioned(&old)
    }

    /// 删除技能——留痕可恢复（spec「删除状态在后续会话生效并可审计」）：
    /// 当前版本先归档到 `<id>/.history/v<N>.md`，耐久发布 `.deleted` 后再移除
    /// `SKILL.md` 与旧 json。读取和删除同锁，中间态失败关闩并保留原文件证据。
    /// 所以删除后技能立即停止注入；`.history/` 保留，`rollback_skill` 可恢复任一版本。
    /// 不存在返回 Ok(false)；标记已存在（已删除）也返回 Ok(false)。
    pub fn remove_skill_versioned(&self, id: &str) -> anyhow::Result<bool> {
        let id = id.trim();
        Self::validate_skill_id(id)?;
        let coordination = self.skill_write_lock()?;
        let _write = coordination.lock();
        coordination.ensure_available()?;
        anyhow::ensure!(cfg!(unix), "当前平台缺少耐久技能删除后端");
        let dir = self.skills_dir()?;
        let skill_dir = dir.join(id);
        check_skill_file_target(&skill_dir.join(".deleted"))?;
        let current = read_current_skill(&dir, id)?;
        let _history = read_skill_history_at(&dir, id, current.as_ref(), true)?;
        let live = skill_dir.join("SKILL.md").exists();
        let legacy = dir.join(format!("{id}.json"));
        let standard_slot_exists = match std::fs::symlink_metadata(&skill_dir) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            !standard_slot_exists || current.is_some() || !legacy.exists(),
            "标准技能槽已存在但当前定义不可用；不回退或删除同id旧JSON"
        );
        if !live && !legacy.exists() {
            return Ok(false);
        }
        let current = current.context("技能当前定义不可完整核验，拒绝删除")?;
        check_skill_removable(&legacy)?;
        if !live {
            coordination.publish_legacy_baseline(&dir, &current, &|| Ok(()))?;
        }
        let hist = skill_dir.join(".history");
        std::fs::create_dir_all(&hist)?;
        coordination.archive(
            &hist.join(format!("v{}.md", current.version)),
            &render_skill_md(&current),
        )?;
        // 先耐久发布删除标记，再移除旧JSON及当前正文；读取持同一根锁，不观察中间态。
        // 任一删除/同步失败保留部分状态并关闩，不把旧JSON重新暴露为可用技能。
        coordination.publish(
            &skill_dir.join(".deleted"),
            &crate::types::now_iso(),
            &|| Ok(()),
            || {
                #[cfg(test)]
                coordination.barrier(super::skill_commit::SkillCommitBarrier::AfterMarker)?;
                remove_skill_file_if_present(&legacy)?;
                std::fs::remove_file(skill_dir.join("SKILL.md"))?;
                #[cfg(test)]
                coordination.barrier(super::skill_commit::SkillCommitBarrier::AfterLiveRemoval)?;
                coordination.sync_directory(&skill_dir)
            },
        )?;
        self.remove_skill_usage(id);
        Ok(true)
    }

    fn validate_skill_id(id: &str) -> anyhow::Result<()> {
        if id.is_empty()
            || id.len() > 64
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            anyhow::bail!("非法技能 id: {id}（仅允许字母/数字/-/_）");
        }
        Ok(())
    }

    // ---------------- 协议层（`<组目录>/protocol/*.md`，frontmatter 驱动按需注入） ----------------

    /// 装载激活组的协议文档（热装载；无 frontmatter 的 .md 跳过，坏 frontmatter 跳过并告警）
    pub fn load_protocols(&self) -> anyhow::Result<Vec<crate::types::ProtocolDef>> {
        self.protocols_in_group(&self.active_group())
    }

    /// 装载指定组的协议文档（目录不存在返回空表；注入点与触发词见文件 frontmatter）
    pub fn protocols_in_group(&self, gid: &str) -> anyhow::Result<Vec<crate::types::ProtocolDef>> {
        let dir = {
            let groups = self.groups.read();
            let Some(g) = groups.get(gid) else {
                return Ok(vec![]);
            };
            g.dir.join("protocol")
        };
        if !dir.exists() {
            return Ok(vec![]);
        }
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|x| x == "md").unwrap_or(false))
            .collect();
        files.sort();
        let mut out = Vec::new();
        for f in files {
            let raw = std::fs::read_to_string(&f)?;
            match parse_protocol_doc(&raw) {
                Ok(Some(p)) => out.push(p),
                Ok(None) => {} // 无 frontmatter：普通文档，不参与注入（如 README）
                Err(why) => eprintln!("协议文档跳过（{why}）：{}", f.display()),
            }
        }
        Ok(out)
    }
}

/// 写入前读取确切目标；损坏的SKILL.md不是空目录，也不能回退同id旧JSON覆盖私域。
fn read_current_skill(dir: &Path, id: &str) -> anyhow::Result<Option<crate::types::SkillDef>> {
    let path = dir.join(id).join("SKILL.md");
    check_skill_file_target(&path)?;
    let skill = match read_skill_file(&path) {
        Ok(raw) => {
            anyhow::ensure!(
                read_skill_deleted_at(&dir.join(id).join(".deleted"))?.is_none(),
                "技能正文与删除标记同时存在；状态待核验，不续写"
            );
            parse_skill_md(&raw)
                .map_err(anyhow::Error::msg)?
                .ok_or_else(|| anyhow::anyhow!("原技能范围无法完整读取；不覆盖"))?
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            if read_skill_deleted_at(&dir.join(id).join(".deleted"))?.is_some() {
                return Ok(None);
            }
            anyhow::ensure!(
                matches!(std::fs::symlink_metadata(dir.join(id)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound),
                "标准技能槽存在但当前定义/删除证明缺失；不回退旧JSON或猜测续写"
            );
            let path = dir.join(format!("{id}.json"));
            check_skill_file_target(&path)?;
            match read_skill_file(&path) {
                Ok(raw) => serde_json::from_str(&raw)?,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(skill.id == id, "原技能存储身份不符；不覆盖");
    Ok(Some(skill))
}

/// 元数据和正文一起有界读取；半截、超限和路径错误都不能被当作空技能。
pub(super) fn read_skill_file(path: &Path) -> anyhow::Result<String> {
    use std::io::Read;
    check_skill_file_target(path)?;
    anyhow::ensure!(
        std::fs::symlink_metadata(path)?.is_file(),
        "技能来源不是常规文件"
    );
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    anyhow::ensure!(file.metadata()?.is_file(), "技能来源不是常规文件");
    let mut raw = String::new();
    file.take(MAX_SKILL_FILE_BYTES as u64 + 1)
        .read_to_string(&mut raw)?;
    anyhow::ensure!(
        raw.len() <= MAX_SKILL_FILE_BYTES,
        "技能文件超过完整读取上限"
    );
    Ok(raw)
}

fn check_skill_removable(path: &Path) -> anyhow::Result<()> {
    check_skill_file_target(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => anyhow::ensure!(
            metadata.is_file(),
            "技能清理目标不是常规文件；不先发布新状态"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn remove_skill_file_if_present(path: &Path) -> anyhow::Result<()> {
    check_skill_removable(path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// 删除标记必须完整、有界且非空；不强加新时间格式，兼容原有非空标记。
fn read_skill_deleted_at(path: &Path) -> anyhow::Result<Option<String>> {
    check_skill_file_target(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(_) => {
            let at = read_skill_file(path)?.trim().to_string();
            anyhow::ensure!(!at.is_empty(), "技能删除标记为空，状态不可核验");
            Ok(Some(at))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn same_skill_scope(previous: &crate::types::SkillDef, next: &crate::types::SkillDef) -> bool {
    use crate::types::SkillVisibility::Scoped;
    match (&previous.visibility, &next.visibility) {
        (Some(Scoped(old)), Some(Scoped(new))) => {
            old.version == new.version
                && old.domain == new.domain
                && old.source_generation == new.source_generation
                && old.agent == new.agent
                && old.session_only == new.session_only
                && (!old.session_only
                    || (old.source_session == new.source_session
                        && old.source_created_at == new.source_created_at))
                && previous.agents == next.agents
        }
        (Some(Scoped(_)), _) | (_, Some(Scoped(_))) => false,
        (None, _) if previous.source.trim().eq_ignore_ascii_case("learning") => {
            next.visibility.is_none() && next.source.trim().eq_ignore_ascii_case("learning")
        }
        _ => true,
    }
}

/// 历史不可覆盖；发生部分写入时保留待核验证据，不能重新截断后冒充原归档。
#[cfg(test)]
fn archive_skill_file(path: &Path, content: &str) -> anyhow::Result<()> {
    use std::io::Write;
    check_skill_file_target(path)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            anyhow::ensure!(
                read_skill_file(path)? == content,
                "技能归档已存在但内容不符；保留原证据"
            );
        }
        Err(error) => return Err(error.into()),
    }
    std::fs::File::open(
        path.parent()
            .ok_or_else(|| anyhow::anyhow!("技能目录不存在"))?,
    )?
    .sync_all()?;
    Ok(())
}

pub(super) fn check_skill_file_target(path: &Path) -> anyhow::Result<()> {
    for ancestor in path.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(metadata) => anyhow::ensure!(
                !metadata.file_type().is_symlink(),
                "技能路径不能经过符号链接"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// 新版本先完整写入同目录临时文件再替换，不让读取方观察半截visibility或正文。
pub(super) fn replace_skill_file(path: &Path, content: &str) -> anyhow::Result<()> {
    replace_skill_file_checked(path, content, &|| Ok(()))
}

fn replace_skill_file_checked(
    path: &Path,
    content: &str,
    check: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use std::io::Write;
    check_skill_file_target(path)?;
    let temporary = path.with_file_name(format!(".skill-{}.tmp", crate::types::new_id()));
    let result = (|| -> anyhow::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        check()?;
        check_skill_file_target(path)?;
        std::fs::rename(&temporary, path)?;
        std::fs::File::open(
            path.parent()
                .ok_or_else(|| anyhow::anyhow!("技能目录不存在"))?,
        )?
        .sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

/// 归档文件名 `v<N>.md` → N（其它文件名返回 None）。历史清单与版本号续算共用，
/// 两处口径不会漂移。
fn history_version_of(name: &str) -> Option<u64> {
    name.strip_prefix('v')?.strip_suffix(".md")?.parse().ok()
}

/// 历史读取、版本续接与范围核验共用完整有界来源；坏旧版不能被最新一行掩盖。
fn read_skill_history_at(
    dir: &Path,
    id: &str,
    current: Option<&crate::types::SkillDef>,
    reserve_archive: bool,
) -> anyhow::Result<Vec<crate::types::SkillDef>> {
    let hist = dir.join(id).join(".history");
    check_skill_file_target(&hist)?;
    let entries = match std::fs::read_dir(&hist) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut versions = std::collections::BTreeMap::new();
    for entry in entries.into_iter().flatten() {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('v') && name.ends_with(".md") {
            let version = history_version_of(&name)
                .ok_or_else(|| anyhow::anyhow!("技能历史版本文件名无效"))?;
            anyhow::ensure!(
                name == format!("v{version}.md"),
                "技能历史版本文件名存在歧义"
            );
            anyhow::ensure!(
                versions.insert(version, entry.path()).is_none(),
                "技能历史版本重复"
            );
            anyhow::ensure!(
                versions.len() <= MAX_SKILL_HISTORY_VERSIONS,
                "技能历史超过完整版本数上限"
            );
        }
    }
    let mut total = 0usize;
    let mut definitions: Vec<crate::types::SkillDef> = Vec::new();
    for (version, path) in versions {
        let raw = read_skill_file(&path)?;
        total = total.saturating_add(raw.len());
        anyhow::ensure!(total <= MAX_SKILL_HISTORY_BYTES, "技能历史超过完整读取上限");
        let definition = parse_skill_md(&raw)
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("技能历史缺少完整元数据"))?;
        anyhow::ensure!(
            definition.id == id && definition.version == version,
            "技能历史身份或版本不符"
        );
        if let Some(previous) = definitions.last() {
            anyhow::ensure!(
                previous.version.checked_add(1) == Some(version),
                "技能历史存在版本缺口；不跳过缺失证据"
            );
            anyhow::ensure!(
                same_skill_scope(previous, &definition),
                "技能历史冻结范围不连续；不接管旧范围"
            );
        } else {
            anyhow::ensure!(version <= 1, "技能历史缺少起始版本；不猜测旧链");
        }
        if let Some(current) = current {
            anyhow::ensure!(
                version <= current.version,
                "技能当前版本落后于历史；不猜测版本链"
            );
            if version == current.version {
                anyhow::ensure!(
                    render_skill_md(&definition) == render_skill_md(current),
                    "技能同版本归档与当前内容不符"
                );
            }
        }
        definitions.push(definition);
    }
    if let Some(current) = current {
        if let Some(last) = definitions.last() {
            anyhow::ensure!(
                last.version == current.version
                    || last.version.checked_add(1) == Some(current.version),
                "技能历史与当前版本之间存在缺口"
            );
            anyhow::ensure!(
                same_skill_scope(last, current),
                "技能当前冻结范围与历史不符"
            );
        } else {
            anyhow::ensure!(
                current.version <= 1,
                "技能当前版本缺少完整历史；不以局部正文续写"
            );
        }
    } else {
        let deleted = read_skill_deleted_at(&dir.join(id).join(".deleted"))?.is_some();
        anyhow::ensure!(
            definitions.is_empty() || deleted,
            "技能历史缺少当前定义或删除证明"
        );
        anyhow::ensure!(
            !deleted || !definitions.is_empty(),
            "已删除技能缺少完整范围历史；不猜测恢复"
        );
    }
    if let Some(current) = current.filter(|_| reserve_archive) {
        if definitions
            .last()
            .is_none_or(|last| last.version != current.version)
        {
            let archive_bytes = render_skill_md(current).len();
            anyhow::ensure!(
                archive_bytes <= MAX_SKILL_FILE_BYTES,
                "技能归档渲染后超过完整读取上限；保留原文，不创建不可读历史"
            );
            anyhow::ensure!(
                definitions.len() < MAX_SKILL_HISTORY_VERSIONS
                    && total.saturating_add(archive_bytes) <= MAX_SKILL_HISTORY_BYTES,
                "技能历史容量不足；不先追加一个下次无法完整读取的归档"
            );
        }
    }
    Ok(definitions)
}

/// SKILL.md 渲染：frontmatter（内联列表）+ 空行 + Markdown 正文
pub(crate) fn render_skill_md(s: &crate::types::SkillDef) -> String {
    let mut fm = String::from("---\n");
    fm.push_str(&format!("id: {}\n", s.id));
    fm.push_str(&format!(
        "name: {}\n",
        serde_json::to_string(&s.name).expect("技能元数据可序列化")
    ));
    if !s.description.trim().is_empty() {
        fm.push_str(&format!(
            "description: {}\n",
            serde_json::to_string(&s.description).expect("技能元数据可序列化")
        ));
    }
    if !s.triggers.is_empty() {
        fm.push_str(&format!(
            "triggers: {}\n",
            serde_json::to_string(&s.triggers).expect("技能列表可序列化")
        ));
    }
    if !s.agents.is_empty() {
        fm.push_str(&format!(
            "agents: {}\n",
            serde_json::to_string(&s.agents).expect("技能列表可序列化")
        ));
    }
    if !s.required_tools.is_empty() {
        fm.push_str(&format!(
            "requiredTools: {}\n",
            serde_json::to_string(&s.required_tools).expect("技能列表可序列化")
        ));
    }
    if !s.dependencies.is_empty() {
        fm.push_str(&format!(
            "dependencies: {}\n",
            serde_json::to_string(&s.dependencies).expect("技能列表可序列化")
        ));
    }
    if !s.created_at.trim().is_empty() {
        fm.push_str(&format!(
            "createdAt: {}\n",
            serde_json::to_string(&s.created_at).expect("技能元数据可序列化")
        ));
    }
    if !s.source.trim().is_empty() {
        fm.push_str(&format!(
            "source: {}\n",
            serde_json::to_string(&s.source).expect("技能元数据可序列化")
        ));
    }
    if s.version > 0 {
        fm.push_str(&format!("version: {}\n", s.version));
    }
    if !s.updated_at.trim().is_empty() {
        fm.push_str(&format!(
            "updatedAt: {}\n",
            serde_json::to_string(&s.updated_at).expect("技能元数据可序列化")
        ));
    }
    if let Some(visibility) = &s.visibility {
        // 单行JSON是YAML子集；严格解析，损坏/未知范围不得降格为全局技能。
        fm.push_str(&format!(
            "visibility: {}\n",
            serde_json::to_string(visibility).expect("技能范围可序列化")
        ));
    }
    fm.push_str("---\n\n");
    fm.push_str(s.instructions.trim());
    fm.push('\n');
    fm
}

/// 迁移前证明旧定义能完整往返标准载体；否则保留原JSON，不先发布不可读的标准槽。
pub(super) fn legacy_skill_baseline(skill: &crate::types::SkillDef) -> anyhow::Result<String> {
    let content = render_skill_md(skill);
    let parsed = parse_skill_md(&content)
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("旧技能缺少可完整迁移的定义"))?;
    anyhow::ensure!(
        render_skill_md(&parsed) == content,
        "旧技能无法无损往返标准版本库；保留原JSON"
    );
    Ok(content)
}

// ---------------------------------------------------------------- 协议文档 frontmatter 解析

/// 解析协议文档：`---` 包裹的 frontmatter（`key: value`；列表用 `[a, b]`）+ 正文。
/// 无 frontmatter 返回 Ok(None)；有 frontmatter 但未闭合或缺 id/name 返回 Err。
fn parse_protocol_doc(raw: &str) -> Result<Option<crate::types::ProtocolDef>, String> {
    let raw = raw.trim_start_matches('\u{feff}');
    let mut lines = raw.lines();
    if lines.next().map(|l| l.trim()) != Some("---") {
        return Ok(None);
    }
    let mut id = String::new();
    let mut name = String::new();
    let mut description = String::new();
    let mut triggers: Vec<String> = Vec::new();
    let mut agents: Vec<String> = Vec::new();
    let mut scope = String::new();
    let mut closed = false;
    for line in &mut lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "id" => id = v.to_string(),
            "name" => name = v.to_string(),
            "description" => description = v.to_string(),
            "triggers" => triggers = parse_inline_list(v),
            "agents" => agents = parse_inline_list(v),
            "scope" => {
                scope = match v {
                    "plan" | "unit" => v.to_string(),
                    _ => "both".to_string(),
                }
            }
            _ => {}
        }
    }
    if !closed {
        return Err("frontmatter 未闭合".into());
    }
    if id.trim().is_empty() || name.trim().is_empty() {
        return Err("缺少 id 或 name".into());
    }
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    Ok(Some(crate::types::ProtocolDef {
        id: id.trim().to_string(),
        name: name.trim().to_string(),
        description: description.trim().to_string(),
        triggers,
        scope,
        agents,
        body,
    }))
}

/// 行内列表：`[a, b, c]`（逗号 / 顿号分隔；空 `[]` = 空列表）
fn parse_inline_list(v: &str) -> Vec<String> {
    let inner = v.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split([',', '，', '、'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn parse_skill_scalar(value: &str) -> Result<String, String> {
    if value.starts_with('"') {
        return serde_json::from_str(value).map_err(|_| "技能字符串引号或转义无效".into());
    }
    if let Some(value) = value.strip_prefix('\'') {
        return value
            .strip_suffix('\'')
            .map(|value| value.replace("''", "'"))
            .ok_or_else(|| "技能字符串单引号未闭合".into());
    }
    Ok(value.to_string())
}

fn parse_skill_list(value: &str) -> Result<Vec<String>, String> {
    if let Ok(items) = serde_json::from_str::<Vec<String>>(value) {
        return Ok(items);
    }
    if value.starts_with('[') != value.ends_with(']') {
        return Err("技能列表方括号未闭合".into());
    }
    let inner = value
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(value);
    // 新格式使用JSON列表保留逗号/顿号与引号；坏JSON不能被宽松拆成新的适用个体。
    if inner.trim_start().starts_with('"') {
        return Err("技能列表引号或转义无效".into());
    }
    parse_inline_list(value)
        .into_iter()
        .map(|item| parse_skill_scalar(&item))
        .collect()
}

/// SKILL.md frontmatter 解析：`---` 包裹的元数据头 + Markdown 正文 = instructions。
/// 行级解析（与 protocol 文档同风格，零 YAML 依赖）；支持 triggers/agents 的
/// 内联列表（`[a, b]`）与逐行 `- item` 两种写法。无 frontmatter 返回 None。
fn parse_skill_md(raw: &str) -> Result<Option<crate::types::SkillDef>, String> {
    if raw.len() > MAX_SKILL_FILE_BYTES {
        return Err("技能文件超过512 KiB完整读取上限".into());
    }
    let raw = raw.trim_start_matches('\u{feff}');
    let mut lines = raw.lines();
    if lines.next().map(|l| l.trim()) != Some("---") {
        return Ok(None);
    }
    let mut id = String::new();
    let mut name = String::new();
    let mut description = String::new();
    let mut triggers: Vec<String> = Vec::new();
    let mut agents: Vec<String> = Vec::new();
    let mut required_tools: Vec<String> = Vec::new();
    let mut dependencies: Vec<String> = Vec::new();
    let mut created_at = String::new();
    let mut source = String::new();
    let mut version: u64 = 0;
    let mut updated_at = String::new();
    let mut visibility = None;
    let mut closed = false;
    let mut seen = std::collections::HashSet::new();
    // 逐行列表项的归属：跟随最近声明的列表字段。
    let mut list_field: u8 = 0; // 0=无 1=triggers 2=agents 3=requiredTools 4=dependencies
    for line in &mut lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        if let Some(item) = line.trim().strip_prefix("- ") {
            let item = parse_skill_scalar(item.trim())?;
            if item.is_empty() {
                continue;
            }
            match list_field {
                2 => agents.push(item),
                1 => triggers.push(item),
                3 => required_tools.push(item),
                4 => dependencies.push(item),
                _ => {}
            }
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        let key = match k {
            "requiredTools" | "required_tools" | "tools" => "requiredTools",
            "dependencies" | "dependsOn" | "depends_on" => "dependencies",
            "createdAt" | "created_at" => "createdAt",
            "updatedAt" | "updated_at" => "updatedAt",
            other => other,
        };
        if matches!(
            key,
            "id" | "name"
                | "description"
                | "triggers"
                | "agents"
                | "requiredTools"
                | "dependencies"
                | "createdAt"
                | "source"
                | "version"
                | "updatedAt"
                | "visibility"
        ) && !seen.insert(key.to_string())
        {
            return Err("技能元数据字段重复".into());
        }
        if !matches!(
            key,
            "triggers" | "agents" | "requiredTools" | "dependencies"
        ) {
            list_field = 0;
        }
        match k {
            "id" => id = parse_skill_scalar(v)?,
            "name" => name = parse_skill_scalar(v)?,
            "description" => description = parse_skill_scalar(v)?,
            "triggers" => {
                triggers = parse_skill_list(v)?;
                list_field = 1;
            }
            "agents" => {
                agents = parse_skill_list(v)?;
                list_field = 2;
            }
            "requiredTools" | "required_tools" | "tools" => {
                required_tools = parse_skill_list(v)?;
                list_field = 3;
            }
            "dependencies" | "dependsOn" | "depends_on" => {
                dependencies = parse_skill_list(v)?;
                list_field = 4;
            }
            "createdAt" | "created_at" => created_at = parse_skill_scalar(v)?,
            "source" => source = parse_skill_scalar(v)?,
            "version" => version = v.parse::<u64>().map_err(|_| "技能版本号无效".to_string())?,
            "updatedAt" | "updated_at" => updated_at = parse_skill_scalar(v)?,
            "visibility" => {
                if visibility.is_some() {
                    return Err("技能范围字段重复".into());
                }
                visibility = Some(
                    serde_json::from_str(v).map_err(|_| "技能范围格式或版本不可用".to_string())?,
                );
            }
            _ => {}
        }
    }
    if !closed {
        return Err("frontmatter 未闭合".into());
    }
    if id.trim().is_empty() || name.trim().is_empty() {
        return Err("id/name 不能为空".into());
    }
    let instructions: String = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    if instructions.is_empty() {
        return Err("正文（instructions）不能为空".into());
    }
    Ok(Some(crate::types::SkillDef {
        id,
        name,
        description,
        triggers,
        instructions,
        agents,
        required_tools,
        dependencies,
        created_at,
        use_count: 0,
        success_count: 0,
        last_used_at: String::new(),
        source,
        version,
        updated_at,
        visibility,
    }))
}

#[cfg(test)]
mod protocol_parse_tests {
    use super::*;

    #[test]
    fn 协议frontmatter解析_元数据与正文分离() {
        let raw = "---\nid: debug\nname: 调试协议\ndescription: 定位\nscope: unit\ntriggers: [调试, 报错]\nagents: [review-agent]\n---\n# 调试协议\n\n正文第一行\n";
        let p = parse_protocol_doc(raw).unwrap().unwrap();
        assert_eq!(p.id, "debug");
        assert_eq!(p.name, "调试协议");
        assert_eq!(p.scope, "unit");
        assert_eq!(p.triggers, vec!["调试", "报错"]);
        assert_eq!(p.agents, vec!["review-agent"]);
        assert!(p.body.starts_with("# 调试协议"));
        assert!(!p.injects_plan() && p.injects_unit());
    }

    #[test]
    fn 无frontmatter跳过_坏frontmatter报错() {
        assert!(parse_protocol_doc("# 普通文档\n无元数据")
            .unwrap()
            .is_none());
        assert!(parse_protocol_doc("---\nname: 缺 id\n---\n正文").is_err());
        assert!(parse_protocol_doc("---\nid: x\nname: y\n正文未闭合").is_err());
    }

    #[test]
    fn 缺省范围both_未知范围归both() {
        let raw = "---\nid: a\nname: A\nscope: 火星\n---\n正文";
        let p = parse_protocol_doc(raw).unwrap().unwrap();
        assert_eq!(p.scope, "both");
        assert!(p.injects_plan() && p.injects_unit());
    }
}

#[cfg(test)]
mod skills_dir_tests {
    use super::*;

    /// 生产同构布局：<workspace>/entities 作为 agents_dir（config.rs 口径）
    fn mk_registry(tag: &str) -> (LocalRegistry, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("exm-skills-{tag}-{}", crate::types::new_id()));
        let reg = LocalRegistry::new(root.join("entities")).unwrap();
        (reg, root)
    }

    fn mk_skill(dir: &std::path::Path, id: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let s = serde_json::json!({
            "id": id, "name": id, "description": "测试技能",
            "triggers": [id], "instructions": "测试指令"
        });
        std::fs::write(dir.join(format!("{id}.json")), s.to_string()).unwrap();
    }

    /// 技能目录修复回归：读取路径必须是 entities/skills（技能实体的真实存放地；
    /// 此前解析到项目根 skills/——重组遗留路径，容器内恒为空导致技能面全空）
    #[test]
    fn 技能目录_新路径优先() {
        let (reg, root) = mk_registry("new");
        let dir = reg.skills_dir().unwrap();
        assert_eq!(
            dir,
            root.join("entities").join("skills"),
            "技能目录应解析到 entities/skills"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 旧目录存量自动迁移：老部署技能在根 skills/ → 迁到 entities/skills 后可读
    #[test]
    fn 技能目录_旧目录迁移() {
        let (reg, root) = mk_registry("mig");
        mk_skill(&root.join("skills"), "legacy");
        // skills_dir 解析即迁移：legacy 应已搬到新目录
        let dir = reg.skills_dir().unwrap();
        assert!(dir.join("legacy.json").exists(), "旧技能应已迁移到新目录");
        let list = reg.load_skills().unwrap();
        assert!(
            list.iter().any(|s| s.id == "legacy"),
            "迁移后可装载：{list:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 旧目录迁移不能只搬JSON_私域定义历史删除标记一并保留() {
        let (reg, root) = mk_registry("migrate-whole-directory");
        let old = root.join("skills");
        mk_skill(&old, "legacy");
        std::fs::create_dir_all(old.join("private/.history")).unwrap();
        let original = "---\nid: private\nname: private\nsource: learning\n---\n旧私域原件\n";
        std::fs::write(old.join("private/SKILL.md"), original).unwrap();
        std::fs::write(old.join("private/.history/v0.md"), original).unwrap();
        std::fs::create_dir_all(old.join("removed/.history")).unwrap();
        std::fs::write(old.join("removed/.deleted"), "retained-marker").unwrap();
        assert_eq!(reg.load_skills_readonly().unwrap().len(), 2);
        assert!(old.exists(), "只读清单不能抢先迁移");
        let new = reg.skills_dir().unwrap();
        assert!(!old.exists());
        assert_eq!(
            std::fs::read_to_string(new.join("private/SKILL.md")).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read_to_string(new.join("private/.history/v0.md")).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read_to_string(new.join("removed/.deleted")).unwrap(),
            "retained-marker"
        );
        assert!(new.join("legacy.json").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn 标准目录损坏或符号链接不能复活旧目录中的全局技能() {
        let (reg, root) = mk_registry("directory-no-fallback");
        let current = root.join("entities/skills");
        mk_skill(&root.join("skills"), "stale");
        std::fs::write(&current, "not-a-directory").unwrap();
        assert!(reg.load_skills_readonly().is_err());
        assert!(reg.load_skills().is_err());
        std::fs::remove_file(&current).unwrap();
        std::os::unix::fs::symlink(root.join("missing-target"), &current).unwrap();
        assert!(reg.load_skills_readonly().is_err());
        assert!(reg.load_skills().is_err());
        assert!(
            root.join("skills/stale.json").is_file(),
            "拒绝新目录错误时不顺便迁移旧数据"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// 新旧并存：新目录优先，旧目录不再吞写
    #[test]
    fn 技能目录_并存时新目录优先() {
        let (reg, root) = mk_registry("both");
        mk_skill(&root.join("entities").join("skills"), "fresh");
        mk_skill(&root.join("skills"), "stale");
        let list = reg.load_skills().unwrap();
        assert!(list.iter().any(|s| s.id == "fresh"));
        assert!(!list.iter().any(|s| s.id == "stale"), "并存时只读新目录");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// SKILL.md 往返：write 落 SKILL.md 格式，load 原样读回（通用标准格式的主链路）
    #[test]
    fn 技能_skillmd往返() {
        let (reg, root) = mk_registry("md");
        let s = crate::types::SkillDef {
            id: "rt-skill".into(),
            name: "往返技能".into(),
            description: "验证 SKILL.md 读写".into(),
            triggers: vec!["往返".into(), "roundtrip".into()],
            instructions: "1) 约束一\n2) 约束二".into(),
            agents: vec![],
            created_at: "2026-10-31T00:00:00.000Z".into(),
            ..Default::default()
        };
        reg.write_skill(&s).unwrap();
        let dir = reg.skills_dir().unwrap();
        assert!(
            dir.join("rt-skill/SKILL.md").exists(),
            "写入应为 SKILL.md 格式"
        );
        let list = reg.load_skills().unwrap();
        let got = list.iter().find(|x| x.id == "rt-skill").expect("应可读回");
        assert_eq!(got.name, "往返技能");
        assert_eq!(
            got.triggers,
            vec!["往返".to_string(), "roundtrip".to_string()]
        );
        assert!(got.instructions.contains("约束一"));
        assert!(got.agents.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 同 id 双源：SKILL.md 优先，旧 json 不分叉；write 后旧 json 被清
    #[test]
    fn 技能_同id双源skillmd优先() {
        let (reg, root) = mk_registry("dup");
        let skills = root.join("entities").join("skills");
        // 旧 json 版本
        mk_skill(&skills, "dual");
        // SKILL.md 版本（内容不同）
        std::fs::create_dir_all(skills.join("dual")).unwrap();
        std::fs::write(
            skills.join("dual/SKILL.md"),
            "---\nid: dual\nname: MD版\n---\n\nMD 正文\n",
        )
        .unwrap();
        let list = reg.load_skills().unwrap();
        let got = list.iter().find(|x| x.id == "dual").unwrap();
        assert_eq!(got.name, "MD版", "SKILL.md 应优先于旧 json");
        // write 清旧 json
        reg.write_skill(&crate::types::SkillDef {
            id: "dual".into(),
            name: "新版".into(),
            description: String::new(),
            triggers: vec![],
            instructions: "新正文".into(),
            agents: vec![],
            created_at: String::new(),
            ..Default::default()
        })
        .unwrap();
        assert!(
            !skills.join("dual.json").exists(),
            "write 应清除同 id 旧 json"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// SKILL.md 解析：逐行列表项写法 + frontmatter 异常路径
    #[test]
    fn 技能_skillmd解析_逐行列表与异常() {
        // 逐行列表
        let md = "---\nid: line-list\nname: 逐行\ntriggers:\n  - 甲\n  - 乙\nagents:\n  - machina\nrequiredTools:\n  - browser\ndependencies: [chromium, fonts] \n---\n\n正文\n";
        let s = parse_skill_md(md).unwrap().unwrap();
        assert_eq!(s.triggers, vec!["甲".to_string(), "乙".to_string()]);
        assert_eq!(s.agents, vec!["machina".to_string()]);
        assert_eq!(s.required_tools, vec!["browser".to_string()]);
        assert_eq!(
            s.dependencies,
            vec!["chromium".to_string(), "fonts".to_string()]
        );
        // 无 frontmatter
        assert!(parse_skill_md("没有头").unwrap().is_none());
        // 未闭合
        assert!(parse_skill_md("---\nid: x\nname: y\n").is_err());
        // 缺正文
        assert!(parse_skill_md("---\nid: x\nname: y\n---\n").is_err());
    }

    #[test]
    fn 技能目录_坏文件不隐藏有效技能且返回逐文件诊断() {
        let (reg, root) = mk_registry("diagnostics");
        let skills = root.join("entities/skills");
        std::fs::create_dir_all(skills.join("valid")).unwrap();
        std::fs::write(
            skills.join("valid/SKILL.md"),
            "---\nid: valid\nname: 有效技能\nrequiredTools: [read]\n---\n正文\n",
        )
        .unwrap();
        std::fs::create_dir_all(skills.join("broken")).unwrap();
        std::fs::write(skills.join("broken/SKILL.md"), "---\nid: broken\n").unwrap();
        std::fs::write(skills.join("legacy.json"), "{not-json").unwrap();

        let (loaded, diagnostics) = reg.load_skills_readonly_diagnostics().unwrap();
        assert_eq!(
            loaded.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["valid"]
        );
        assert_eq!(loaded[0].required_tools, vec!["read"]);
        assert_eq!(
            diagnostics.len(),
            2,
            "每个坏文件都应独立诊断：{diagnostics:?}"
        );
        assert!(diagnostics.iter().all(|item| item.contains("校验失败")));
        let _ = std::fs::remove_dir_all(root);
    }

    /// 技能使用统计侧车 + 导入导出往返：统计不污染 SKILL.md，删除时一并清理
    #[test]
    fn 技能_使用统计与导入导出() {
        let (reg, root) = mk_registry("usage");
        let md = "---\nid: use-me\nname: 统计往返\ntriggers: [统计]\n---\n\n按步骤执行\n";
        let s = reg.import_skill_md(md).unwrap();
        assert_eq!(s.id, "use-me");
        assert_eq!(s.source, "import");
        reg.record_skill_use("use-me", true);
        reg.record_skill_use("use-me", false);
        let got = reg
            .load_skills()
            .unwrap()
            .into_iter()
            .find(|x| x.id == "use-me")
            .expect("导入后可读回");
        assert_eq!(got.use_count, 2);
        assert_eq!(got.success_count, 1);
        assert!(!got.last_used_at.is_empty());
        let exported = reg.export_skill_md("use-me").unwrap().unwrap();
        assert!(exported.contains("id: use-me"));
        assert!(exported.contains("按步骤执行"));
        assert!(!exported.contains("useCount"), "统计不应写入 SKILL.md");
        assert!(reg.remove_skill("use-me").unwrap());
        // 路径穿越防护：非法 id 直接拒绝（删除路径由 id 拼接）
        assert!(reg.remove_skill("../../evil").is_err());
        // 同名重建：旧统计已被清理，不继承
        reg.import_skill_md(md).unwrap();
        let again = reg
            .load_skills()
            .unwrap()
            .into_iter()
            .find(|x| x.id == "use-me")
            .unwrap();
        assert_eq!(again.use_count, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 会话归属路由（切换人设无效的回归锚点）：轮次作用域（task-local）按
    /// 会话 group_id（single:<id> / 组名）对齐交互上下文；全局激活态零污染——
    /// 并发轮次 / REST / 通道绑定读到的始终是各自显式设置的上下文。
    #[tokio::test]
    async fn 交互上下文_轮次作用域与全局零污染() {
        let dir = std::env::temp_dir().join(format!("exm-ctx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::ExmConfig::load(&dir);
        cfg.use_mock = true;
        let core = crate::Core::with_config(cfg).expect("创建 Core 失败");
        let reg = core.registry();

        // 造两个组 + 一个单智能体
        reg.create_group(Some("g1".into()), "组一", "").unwrap();
        reg.create_group(Some("g2".into()), "组二", "").unwrap();
        reg.set_active_group("g1").unwrap();
        reg.upsert_single(
            crate::types::AgentDefinition {
                name: "单体".into(),
                identifier: "solo-x".into(),
                domain: "测试".into(),
                tier: crate::types::Tier::Orchestrator,
                description: "测试单智能体".into(),
                capabilities: vec![],
                tools: vec![],
                when_to_call: String::new(),
                link: None,
                link_mode: Default::default(),
                max_steps: None,
                dependencies: vec![],
                composable_with: vec![],
                input_schema: Default::default(),
                output_schema: Default::default(),
                prompt_file: String::new(),
                model_hint: None,
                model_routing: None,
            },
            None,
        )
        .unwrap();

        // 全局态：g1 组模式
        assert_eq!(reg.active_group(), "g1");
        assert!(reg.active_single().is_none());

        // 轮次作用域内：对齐到单智能体会话（single:solo-x）→ 单智能体模式生效
        round_scope_decl::ROUND_SCOPE
            .scope(Some(("g1".into(), Some("solo-x".into()))), async {
                assert_eq!(reg.active_single().as_deref(), Some("solo-x"));
                assert!(reg.single_mode());
                assert_eq!(reg.active_scope(), "single:solo-x");
            })
            .await;

        // 作用域外：全局态未被污染（仍 g1 组模式）
        assert_eq!(reg.active_group(), "g1");
        assert!(reg.active_single().is_none());

        // 轮次作用域内：对齐到组会话（g2）→ 组模式生效
        round_scope_decl::ROUND_SCOPE
            .scope(Some(("g2".into(), None)), async {
                assert_eq!(reg.active_group(), "g2");
                assert!(!reg.single_mode());
            })
            .await;

        // 作用域外：仍是 g1
        assert_eq!(reg.active_group(), "g1");

        // 无作用域（不在轮次内）：回落全局激活态
        // （已在上面断言）

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// capability-parity 6.5 版本化写入：格式错误/敏感内容拒绝时旧版本不变；
/// 成功更新归档旧版本；回滚以旧内容写新版本（版本号单调递增）。
#[cfg(test)]
mod versioned_write_tests {
    use super::super::*;
    use super::{
        archive_skill_file, parse_skill_list, parse_skill_md, read_current_skill, render_skill_md,
        MAX_SKILL_FILE_BYTES,
    };
    use crate::types::SkillDef;

    fn mk_registry(tag: &str) -> (LocalRegistry, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("exm-skv-{tag}-{}", crate::types::new_id()));
        let reg = LocalRegistry::new(root.join("entities")).unwrap();
        (reg, root)
    }

    fn skill(id: &str, instructions: &str) -> SkillDef {
        SkillDef {
            id: id.into(),
            name: format!("技能-{id}"),
            description: String::new(),
            triggers: vec!["触发".into()],
            instructions: instructions.into(),
            agents: vec![],
            required_tools: vec![],
            dependencies: vec![],
            created_at: String::new(),
            use_count: 0,
            success_count: 0,
            last_used_at: String::new(),
            source: String::new(),
            version: 0,
            updated_at: String::new(),
            visibility: None,
        }
    }

    #[test]
    fn 范围字段损坏重复和元数据换行均不能降格为全局_损坏原文不被覆盖() {
        let (reg, _root) = mk_registry("scope-fields");
        let mut private = skill("private-format", "完整技能正文。");
        private.source = "learning".into();
        private.visibility = Some(crate::types::SkillVisibility::Scoped(
            crate::types::LearningSourceScope {
                version: 1,
                source_session: "original-source".into(),
                source_created_at: "original-time".into(),
                source_generation: None,
                domain: "a".repeat(64),
                session_only: true,
                agent: None,
            },
        ));
        let written = reg.write_skill_versioned(&private).unwrap();
        let raw = render_skill_md(&written);
        assert_eq!(
            parse_skill_md(&raw).unwrap().unwrap().visibility,
            written.visibility
        );
        let corrupt = raw.replace("visibility: ", "visibility: broken ");
        assert!(parse_skill_md(&corrupt).is_err());
        assert!(parse_skill_md(
            &raw.replace("---\n\n", "visibility: {\"kind\":\"global\"}\n---\n\n")
        )
        .is_err());
        let mut injected = private.clone();
        injected.name = "name\nvisibility: {\"kind\":\"global\"}".into();
        assert!(reg.write_skill_versioned(&injected).is_err());
        let path = reg.skills_dir().unwrap().join(&written.id).join("SKILL.md");
        std::fs::write(&path, &corrupt).unwrap();
        assert!(reg.write_skill_versioned(&private).is_err());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            corrupt,
            "读取失败不是不存在，不能覆盖范围证据"
        );
    }

    #[test]
    fn 损坏或删除的标准技能不回退同id旧全局JSON_存储身份不允许冒充() {
        let (reg, _root) = mk_registry("scope-no-fallback");
        let old = skill("same-id", "旧的全局正文不得复活。");
        let dir = reg.skills_dir().unwrap();
        std::fs::create_dir_all(dir.join(&old.id)).unwrap();
        std::fs::write(
            dir.join(format!("{}.json", old.id)),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        let current = dir.join(&old.id).join("SKILL.md");
        std::fs::write(
            &current,
            "---\nid: same-id\nname: private\nvisibility: broken\n---\nprivate body\n",
        )
        .unwrap();
        let (visible, diagnostics) = reg.load_skills_readonly_diagnostics().unwrap();
        assert!(visible.iter().all(|skill| skill.id != old.id));
        assert!(!diagnostics.is_empty());
        std::fs::remove_file(current).unwrap();
        std::fs::write(dir.join(&old.id).join(".deleted"), "deleted").unwrap();
        assert!(reg
            .load_skills_readonly()
            .unwrap()
            .iter()
            .all(|skill| skill.id != old.id));
        assert!(
            reg.write_skill_versioned(&old).is_err(),
            "缺少范围历史的删除标记不能被重建覆盖"
        );
        let disguised = skill("different-id", "不能借文件名冒充身份。");
        std::fs::write(
            dir.join("wrong-name.json"),
            serde_json::to_vec(&disguised).unwrap(),
        )
        .unwrap();
        assert!(reg
            .load_skills_readonly()
            .unwrap()
            .iter()
            .all(|skill| skill.id != disguised.id));
    }

    #[test]
    fn 元数据引号逗号往返不扩大个体列表_重复来源或版本失败关闭() {
        let mut original = skill("metadata-roundtrip", "技能正文。");
        original.name = "名称: \"quoted\"".into();
        original.agents = vec!["one,two".into()];
        original.triggers = vec!["核验、发布".into(), "quoted, phrase".into()];
        original.source = "learning".into();
        let raw = render_skill_md(&original);
        let parsed = parse_skill_md(&raw).unwrap().unwrap();
        assert_eq!(parsed.agents, original.agents);
        assert_eq!(parsed.triggers, original.triggers);
        assert_eq!(parsed.name, original.name);
        assert_eq!(parsed.source, original.source);
        assert!(!parsed.applies_to("one"), "逗号不能在往返后增加获准个体");
        for extra in [
            "source: manual",
            "source: 'learning'",
            "version: broken",
            "agents: []",
        ] {
            assert!(
                parse_skill_md(&raw.replace("---\n\n", &format!("{extra}\n---\n\n"))).is_err(),
                "{extra}"
            );
        }
        let quoted = "---\nid: quoted-source\nname: source\nsource: 'learning'\n---\nbody\n";
        assert_eq!(parse_skill_md(quoted).unwrap().unwrap().source, "learning");
    }

    #[test]
    fn 归档冲突不删除当前技能或改写证据() {
        let (reg, _root) = mk_registry("archive-conflict");
        let current = reg
            .write_skill_versioned(&skill("retain-live", "唯一有效正文。"))
            .unwrap();
        let dir = reg.skills_dir().unwrap().join(&current.id);
        let history = dir
            .join(".history")
            .join(format!("v{}.md", current.version));
        std::fs::write(&history, "corrupt archive retained").unwrap();
        assert!(reg.remove_skill_versioned(&current.id).is_err());
        assert!(dir.join("SKILL.md").is_file());
        assert_eq!(
            std::fs::read_to_string(history).unwrap(),
            "corrupt archive retained"
        );
        assert!(
            reg.load_skills_readonly()
                .unwrap()
                .iter()
                .all(|skill| skill.id != current.id),
            "坏归档也须阻止当前正文继续注入"
        );
    }

    #[test]
    fn 新版本临时文件同步后仍须核权_拒绝时不替换当前正文() {
        let (reg, _root) = mk_registry("pre-rename-authority");
        let original = reg
            .write_skill_versioned(&skill("guarded-rename", "原技能正文。"))
            .unwrap();
        let mut next = original.clone();
        next.instructions = "不得提交的迟到正文。".into();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result = reg.write_skill_versioned_checked(&next, &|| {
            let index = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            anyhow::ensure!(index < 3, "最终提交前原授权已撤回");
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
        let current = reg
            .load_skills_readonly()
            .unwrap()
            .into_iter()
            .find(|skill| skill.id == original.id)
            .unwrap();
        assert_eq!(current.version, original.version);
        assert_eq!(current.instructions, original.instructions);
        let dir = reg.skills_dir().unwrap().join(&original.id);
        assert!(std::fs::read_dir(dir).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")));
    }

    #[test]
    fn 元数据总量过大不能写成下次无法完整读取的技能_旧学习范围不隐式升格() {
        let (reg, _root) = mk_registry("bounded-skill-metadata");
        let original = reg
            .write_skill_versioned(&skill("bounded-metadata", "原正文。"))
            .unwrap();
        let mut oversized = original.clone();
        oversized.description = "x".repeat(MAX_SKILL_FILE_BYTES);
        assert!(reg.write_skill_versioned(&oversized).is_err());
        let current = reg
            .load_skills_readonly()
            .unwrap()
            .into_iter()
            .find(|item| item.id == original.id)
            .unwrap();
        assert_eq!(current.version, original.version);
        assert_eq!(current.instructions, original.instructions);
        let mut legacy = skill("unknown-learning-scope", "旧学习范围不明确。");
        legacy.source = "Learning".into();
        reg.write_skill_versioned(&legacy).unwrap();
        legacy.source = "manual".into();
        assert!(
            reg.write_skill_versioned(&legacy).is_err(),
            "换来源标签不能自动把旧未知学习内容变成全局"
        );
        for malformed in ["[coding-agent", "coding-agent]", "[\"coding-agent\",]"] {
            assert!(parse_skill_list(malformed).is_err(), "{malformed}");
        }
    }

    #[test]
    fn 历史坏行或存储身份不符不渲染为空正文_未提交归档与当前同版只列一次() {
        let (reg, _root) = mk_registry("strict-skill-history");
        let current = reg
            .write_skill_versioned(&skill("strict-history", "当前正文。"))
            .unwrap();
        let path = reg
            .skills_dir()
            .unwrap()
            .join("strict-history/.history/v1.md");
        archive_skill_file(&path, &render_skill_md(&current)).unwrap();
        assert_eq!(reg.skill_history("strict-history").unwrap().len(), 1);
        for corrupt in [
            "not-frontmatter".to_string(),
            render_skill_md(&skill("different-id", "错误身份。")),
        ] {
            std::fs::write(&path, corrupt).unwrap();
            assert!(reg.skill_history_detailed("strict-history").is_err());
            assert!(reg.rollback_skill("strict-history", 1).is_err());
            assert_eq!(
                read_current_skill(&reg.skills_dir().unwrap(), "strict-history")
                    .unwrap()
                    .unwrap()
                    .version,
                current.version
            );
        }
    }

    #[test]
    fn 旧历史损坏或当前落后不能续写删除回滚_完整链恢复后版本才继续() {
        let (reg, _root) = mk_registry("history-chain-admission");
        let first = reg
            .write_skill_versioned(&skill("history-chain", "第一版。"))
            .unwrap();
        let mut update = first.clone();
        update.instructions = "第二版。".into();
        let current = reg.write_skill_versioned(&update).unwrap();
        let dir = reg.skills_dir().unwrap();
        let live = dir.join("history-chain/SKILL.md");
        let history = dir.join("history-chain/.history");
        let original_live = std::fs::read(&live).unwrap();
        let old = history.join("v1.md");
        let original_old = std::fs::read(&old).unwrap();
        std::fs::write(&old, "corrupt earlier version").unwrap();
        assert!(reg.write_skill_versioned(&update).is_err());
        assert!(reg.remove_skill_versioned("history-chain").is_err());
        assert_eq!(std::fs::read(&live).unwrap(), original_live);
        std::fs::write(&old, &original_old).unwrap();
        let mut future = current.clone();
        future.version += 1;
        let future_path = history.join(format!("v{}.md", future.version));
        archive_skill_file(&future_path, &render_skill_md(&future)).unwrap();
        assert!(
            reg.write_skill_versioned(&update).is_err(),
            "当前文件落后于历史不能重用版本号"
        );
        assert!(reg.remove_skill_versioned("history-chain").is_err());
        assert!(reg.rollback_skill("history-chain", first.version).is_err());
        assert_eq!(std::fs::read(&live).unwrap(), original_live);
        std::fs::remove_file(&future_path).unwrap();
        std::fs::write(history.join("v01.md"), original_old).unwrap();
        assert!(
            reg.skill_history_detailed("history-chain").is_err(),
            "同一数值版本的不同文件名不能猜测合并"
        );
        std::fs::remove_file(history.join("v01.md")).unwrap();
        let next = reg.write_skill_versioned(&update).unwrap();
        assert_eq!(next.version, current.version + 1);
    }

    #[test]
    fn 旧原生写入导入删除入口仍共享版本链_删除后不接管原私域() {
        let (reg, _root) = mk_registry("legacy-entry-version-chain");
        let mut private = skill("native-private", "原私域正文。");
        private.source = "learning".into();
        private.visibility = Some(crate::types::SkillVisibility::Scoped(
            crate::types::LearningSourceScope {
                version: 1,
                source_session: "source".into(),
                source_created_at: "source-time".into(),
                source_generation: None,
                domain: "c".repeat(64),
                session_only: true,
                agent: None,
            },
        ));
        reg.write_skill(&private).unwrap();
        private.instructions = "第二版原私域正文。".into();
        reg.write_skill(&private).unwrap();
        let imported = reg.import_skill_md(&render_skill_md(&private)).unwrap();
        assert_eq!(imported.version, 3, "兼容导入回执必须是实际写入版本");
        assert!(reg.remove_skill(&private.id).unwrap());
        assert_eq!(
            reg.skill_history(&private.id).unwrap().len(),
            3,
            "旧删除入口不能抹掉范围历史"
        );
        let mut other = private.clone();
        other.visibility = None;
        other.source = "manual".into();
        assert!(reg.write_skill(&other).is_err());
        let restored = reg.write_skill_versioned(&private).unwrap();
        assert_eq!(restored.version, 4);
        assert_eq!(restored.visibility, imported.visibility);
    }

    #[test]
    fn 显式内容编辑在同锁内保留范围依赖并拒绝过期版本或删除后重建() {
        let (reg, _root) = mk_registry("content-update-cas");
        let mut private = skill("content-edit-private", "原私域正文。");
        private.source = "learning".into();
        private.required_tools = vec!["read".into()];
        private.dependencies = vec!["git".into()];
        private.agents = vec!["worker".into()];
        private.visibility = Some(crate::types::SkillVisibility::Scoped(
            crate::types::LearningSourceScope {
                version: 1,
                source_session: "source-session".into(),
                source_created_at: "created".into(),
                source_generation: None,
                domain: "d".repeat(64),
                session_only: true,
                agent: Some(crate::types::LearningAgentScope {
                    version: 1,
                    identifier: "worker".into(),
                    definition: "e".repeat(64),
                    registration: crate::types::new_id(),
                    group_created_at: None,
                }),
            },
        ));
        let first = reg.write_skill_versioned(&private).unwrap();
        let update = crate::types::SkillContentUpdate {
            expected_version: first.version,
            name: "编辑后名称".into(),
            instructions: "编辑后正文".into(),
            description: None,
            triggers: None,
            agents: None,
            required_tools: None,
            dependencies: None,
        };
        let second = reg.update_skill_content(&first.id, &update).unwrap();
        assert_eq!(second.version, first.version + 1);
        assert_eq!(second.visibility, first.visibility);
        assert_eq!(second.source, first.source);
        assert_eq!(second.agents, first.agents);
        assert_eq!(second.required_tools, first.required_tools);
        assert_eq!(second.dependencies, first.dependencies);
        assert_eq!(second.description, first.description);
        assert!(reg
            .update_skill_content(&first.id, &update)
            .unwrap_err()
            .downcast_ref::<SkillVersionConflict>()
            .is_some());
        assert_eq!(reg.skill_history_snapshot(&first.id).unwrap().0.len(), 2);
        reg.remove_skill_versioned(&first.id).unwrap();
        assert!(
            reg.update_skill_content(
                &first.id,
                &crate::types::SkillContentUpdate {
                    expected_version: second.version,
                    name: second.name.clone(),
                    instructions: second.instructions.clone(),
                    description: None,
                    triggers: None,
                    agents: None,
                    required_tools: None,
                    dependencies: None
                }
            )
            .is_err(),
            "删除后编辑不能隐式恢复/重建"
        );
        let mut global = second.clone();
        global.visibility = Some(crate::types::SkillVisibility::Global);
        assert!(
            reg.write_skill_versioned(&global).is_err(),
            "内容更新之外的原生写入也不能换范围"
        );
    }

    #[test]
    fn 个体冻结范围缺失无效登记代际不能写入_读出历史保留完整范围() {
        let (reg, _root) = mk_registry("history-scope-complete");
        let mut private = skill("history-scoped", "正文。");
        private.source = "learning".into();
        private.agents = vec!["worker".into()];
        let binding = crate::types::LearningSourceScope {
            version: 1,
            source_session: "source".into(),
            source_created_at: "created".into(),
            source_generation: None,
            domain: "f".repeat(64),
            session_only: false,
            agent: Some(crate::types::LearningAgentScope {
                version: 1,
                identifier: "worker".into(),
                definition: "a".repeat(64),
                registration: crate::types::new_id(),
                group_created_at: Some("group-created".into()),
            }),
        };
        private.visibility = Some(crate::types::SkillVisibility::Scoped(binding.clone()));
        let first = reg.write_skill_versioned(&private).unwrap();
        let mut next = first.clone();
        next.instructions = "第二版正文。".into();
        reg.write_skill_versioned(&next).unwrap();
        let rows = reg.skill_history_detailed(&first.id).unwrap();
        assert_eq!(
            rows[0].visibility,
            Some(crate::types::SkillVisibility::Scoped(binding.clone()))
        );
        assert_eq!(
            rows[1].visibility,
            Some(crate::types::SkillVisibility::Scoped(binding.clone()))
        );
        assert_eq!(rows[1].agents, vec!["worker"]);
        let mut malformed = skill("missing-registration", "拒绝正文。");
        malformed.source = "learning".into();
        malformed.agents = vec!["worker".into()];
        let mut bad = binding;
        bad.agent.as_mut().unwrap().registration.clear();
        malformed.visibility = Some(crate::types::SkillVisibility::Scoped(bad));
        assert!(LocalRegistry::validate_skill_update(&malformed).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn 删除标记或历史路径为符号链接不能回退或先写项目外目录() {
        let (reg, root) = mk_registry("history-marker-symlinks");
        let dir = reg.skills_dir().unwrap();
        std::fs::create_dir_all(dir.join("dangling-marker")).unwrap();
        std::fs::write(
            dir.join("dangling-marker.json"),
            serde_json::to_vec(&skill("dangling-marker", "旧全局内容。")).unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            root.join("missing-marker"),
            dir.join("dangling-marker/.deleted"),
        )
        .unwrap();
        assert!(read_current_skill(&dir, "dangling-marker").is_err());
        assert!(reg
            .write_skill_versioned(&skill("dangling-marker", "不可回退旧JSON写入。"))
            .is_err());
        let original = reg
            .write_skill_versioned(&skill("history-link", "安全当前内容。"))
            .unwrap();
        let history = dir.join("history-link/.history");
        std::fs::remove_dir(&history).unwrap();
        let outside = root.join("outside-history");
        std::os::unix::fs::symlink(&outside, &history).unwrap();
        assert!(reg.write_skill_versioned(&original).is_err());
        assert!(reg.remove_skill_versioned(&original.id).is_err());
        assert!(
            !outside.exists(),
            "路径检查必须在create_dir_all之前，不能先创建链接目标"
        );
        assert!(dir.join("history-link/SKILL.md").is_file());
    }

    #[test]
    fn 版本链_创建更新回滚_单调递增() {
        let (reg, _root) = mk_registry("chain");
        // 创建 = v1
        let v1 = reg
            .write_skill_versioned(&skill("deploy", "第一版指令"))
            .unwrap();
        assert_eq!(v1.version, 1);
        // 更新 = v2（v1 归档）
        let v2 = reg
            .write_skill_versioned(&skill("deploy", "第二版指令（金丝雀）"))
            .unwrap();
        assert_eq!(v2.version, 2);
        let hist = reg.skill_history("deploy").unwrap();
        assert_eq!(hist.len(), 2, "历史+当前：{hist:?}");
        // 回滚到 v1：内容恢复、版本号继续递增（v3）
        let v3 = reg.rollback_skill("deploy", 1).unwrap();
        assert_eq!(v3.version, 3);
        let current = reg
            .load_skills()
            .unwrap()
            .into_iter()
            .find(|s| s.id == "deploy")
            .unwrap();
        assert!(
            current.instructions.contains("第一版指令"),
            "回滚后内容恢复旧版"
        );
        assert_eq!(current.version, 3);
    }

    #[test]
    fn 格式错误与敏感内容_旧版本不变() {
        let (reg, _root) = mk_registry("reject");
        let v1 = reg
            .write_skill_versioned(&skill("safe", "正常指令"))
            .unwrap();
        assert_eq!(v1.version, 1);
        // 空 instructions：拒
        let err = reg.write_skill_versioned(&skill("safe", "  ")).unwrap_err();
        assert!(err.to_string().contains("被拒"), "{err}");
        // 敏感内容：拒
        let err = reg
            .write_skill_versioned(&skill("safe", "用 password=hunter2 直连"))
            .unwrap_err();
        assert!(err.to_string().contains("敏感"), "{err}");
        // 非法 id：拒
        let err = reg
            .write_skill_versioned(&skill("bad id!", "内容"))
            .unwrap_err();
        assert!(err.to_string().contains("id"), "{err}");
        // 旧版本原样：v1 内容未动、无 v2
        let current = reg
            .load_skills()
            .unwrap()
            .into_iter()
            .find(|s| s.id == "safe")
            .unwrap();
        assert_eq!(current.version, 1);
        assert!(current.instructions.contains("正常指令"));
        assert!(
            reg.skill_history("safe").unwrap().len() == 1,
            "无半成品历史"
        );
    }

    #[test]
    fn 回滚不存在版本_具体拒绝原因() {
        let (reg, _root) = mk_registry("norollback");
        reg.write_skill_versioned(&skill("x", "内容")).unwrap();
        let err = reg.rollback_skill("x", 9).unwrap_err();
        assert!(err.to_string().contains("不存在"), "{err}");
    }

    /// legacy 技能（无 `version` frontmatter → 读作 0）连续更新两次：legacy **原件**必须
    /// 仍可回滚到。旧实现把它归档成 `v1.md`，第二次更新时归档「当前 v1」又写 `v1.md`，
    /// 原件被覆盖丢失。
    #[test]
    fn legacy技能_v0原件_连续更新不丢失() {
        let (reg, root) = mk_registry("legacy");
        let dir = reg.skills_dir().unwrap();
        // 直接摆一个 legacy 技能（无 version / updatedAt frontmatter）——不经过版本化写入
        std::fs::create_dir_all(dir.join("old")).unwrap();
        std::fs::write(
            dir.join("old/SKILL.md"),
            "---\nid: old\nname: 旧技能\ntriggers: [触发]\n---\nlegacy 原件指令\n",
        )
        .unwrap();
        assert!(root.join("entities").exists());
        let before = reg.load_skills().unwrap().remove(0);
        assert_eq!(before.version, 0, "前置：legacy 技能读作 v0");

        let v1 = reg
            .write_skill_versioned(&skill("old", "第一次更新"))
            .unwrap();
        assert_eq!(v1.version, 1);
        let v2 = reg
            .write_skill_versioned(&skill("old", "第二次更新"))
            .unwrap();
        assert_eq!(v2.version, 2);

        let hist = dir.join("old/.history");
        assert!(
            std::fs::read_to_string(hist.join("v0.md"))
                .unwrap()
                .contains("legacy 原件指令"),
            "legacy 原件应归档为 v0.md 且内容不变"
        );
        assert!(
            std::fs::read_to_string(hist.join("v1.md"))
                .unwrap()
                .contains("第一次更新"),
            "v1 应完整保留"
        );
        // 历史清单把 v0 如实列出，且 v0 可回滚
        let vers: Vec<u64> = reg
            .skill_history("old")
            .unwrap()
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        assert_eq!(vers, vec![0, 1, 2]);
        // 详细版：每行带该版本写时的完整指令——治理面据此看出「这一版写了什么」。
        // 归档文件本就是完整 SKILL.md，这里只是不再把解析结果丢掉。
        let detail = reg.skill_history_detailed("old").unwrap();
        assert_eq!(
            detail.iter().map(|r| r.version).collect::<Vec<_>>(),
            vec![0, 1, 2],
            "与精简版同一版本序列"
        );
        let bodies: Vec<&str> = detail.iter().map(|r| r.instructions.as_str()).collect();
        assert_eq!(
            bodies,
            vec!["legacy 原件指令", "第一次更新", "第二次更新"],
            "各版内容与写入时一致"
        );
        // legacy 原件没有 version/updatedAt frontmatter，但 name 照常解析出来
        assert_eq!(detail[0].name, "旧技能", "legacy 归档行的名称可解析");
        let back = reg.rollback_skill("old", 0).unwrap();
        assert_eq!(back.version, 3, "回滚以新版本行呈现");
        assert_eq!(back.instructions, "legacy 原件指令");
        assert_eq!(back.name, "旧技能", "回滚恢复的是 legacy 原件的完整内容");
    }

    /// 删除是可审计、可恢复的状态，不是抹除：删除后停止加载（不再注入）、历史完整
    /// 可读、`.deleted` 标记在；恢复后续版本号接续而不是从 v1 重来。
    #[test]
    fn 删除留痕_停止加载_历史可读_可恢复且版本续接() {
        let (reg, _root) = mk_registry("delete");
        reg.write_skill_versioned(&skill("d", "第一版")).unwrap();
        reg.write_skill_versioned(&skill("d", "第二版")).unwrap();
        assert!(!reg.skill_is_deleted("d").unwrap());

        assert!(reg.remove_skill_versioned("d").unwrap());
        assert!(
            !reg.remove_skill_versioned("d").unwrap(),
            "重复删除返回 false（幂等）"
        );
        assert!(
            !reg.remove_skill_versioned("never-existed").unwrap(),
            "不存在 → false"
        );
        // 停止加载
        assert!(
            reg.load_skills().unwrap().iter().all(|s| s.id != "d"),
            "删除后不得再被加载/注入"
        );
        assert!(reg.skill_is_deleted("d").unwrap());
        // 历史完整可读：v1、v2 都在，没有「当前版本」行
        let hist = reg.skill_history("d").unwrap();
        let vers: Vec<u64> = hist.iter().map(|(v, _)| *v).collect();
        assert_eq!(vers, vec![1, 2], "删除后历史仍应可审计：{hist:?}");
        // 回滚 = 恢复：以 v1 内容写成新版本，版本号续接（3），不再处于删除态
        let restored = reg.rollback_skill("d", 1).unwrap();
        assert_eq!(
            restored.version, 3,
            "恢复后版本号续接，不得回到 v1 覆盖历史"
        );
        assert_eq!(restored.instructions, "第一版");
        assert!(!reg.skill_is_deleted("d").unwrap());
        let live = reg.load_skills().unwrap().remove(0);
        assert_eq!(live.id, "d");
        assert_eq!(live.version, 3);
        // 历史里 v1/v2 原样保留（恢复没有覆盖它们）
        let vers: Vec<u64> = reg
            .skill_history("d")
            .unwrap()
            .iter()
            .map(|(v, _)| *v)
            .collect();
        assert_eq!(vers, vec![1, 2, 3]);
    }

    /// 删除 legacy 单文件技能（`<id>.json`）：原样搬进历史，同样可恢复。
    #[test]
    fn 删除legacy单文件技能_原件进历史() {
        let (reg, _root) = mk_registry("del-legacy");
        let dir = reg.skills_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("lj.json");
        std::fs::write(
            &legacy,
            serde_json::json!({
                "id": "lj", "name": "旧档", "description": "", "triggers": ["触发"],
                "instructions": "旧档指令", "agents": []
            })
            .to_string(),
        )
        .unwrap();
        assert!(
            reg.load_skills().unwrap().iter().any(|s| s.id == "lj"),
            "前置：旧档可加载"
        );
        assert!(reg.remove_skill_versioned("lj").unwrap());
        assert!(!legacy.exists());
        assert!(reg.load_skills().unwrap().iter().all(|s| s.id != "lj"));
        let raw = std::fs::read_to_string(dir.join("lj/.history/v0.md")).unwrap();
        assert!(raw.contains("旧档指令"), "旧档原件应原样进历史：{raw}");
        assert!(reg.skill_is_deleted("lj").unwrap());
    }

    /// 校验不过（格式/敏感/越界 id）→ Err 且**原技能一个字节不变**，无半成品归档。
    #[test]
    fn 校验失败_原技能不变_无半成品() {
        let (reg, _root) = mk_registry("atomic");
        reg.write_skill_versioned(&skill("a", "好内容")).unwrap();
        let dir = reg.skills_dir().unwrap();
        let before = std::fs::read_to_string(dir.join("a/SKILL.md")).unwrap();
        // 前置：首次写入没有旧版本，不应产生任何归档
        assert!(
            !dir.join("a/.history/v0.md").exists(),
            "首次写入无旧版本可归档"
        );
        let err = reg
            .write_skill_versioned(&skill("a", "令牌 sk-abcdefghijklmnopqrstuvwx"))
            .unwrap_err();
        assert!(err.to_string().contains("敏感"), "{err}");
        let err = reg.write_skill_versioned(&skill("a", "")).unwrap_err();
        assert!(err.to_string().contains("instructions"), "{err}");
        let after = std::fs::read_to_string(dir.join("a/SKILL.md")).unwrap();
        assert_eq!(before, after, "被拒的更新不得改动原技能");
        assert_eq!(
            reg.skill_history("a").unwrap().len(),
            1,
            "不得留下半成品历史"
        );
    }
}
