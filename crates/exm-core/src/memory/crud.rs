//! memory 域分文件（自 memory.rs 按域拆出，纯搬移零行为变更）。

use super::commit::MAX_MEMORY_HISTORY_BYTES;
use super::render::{
    age_days, cap_chars, content_hash, decayed_importance, graph_content_hash_for_entry,
};
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

type SharedMemoryLock = std::sync::Arc<parking_lot::Mutex<()>>;
struct OpenMemory {
    lock: std::sync::Weak<parking_lot::Mutex<()>>,
    admission_closed: std::sync::Arc<AtomicBool>,
}
type MemoryLockMap = std::collections::HashMap<PathBuf, OpenMemory>;
static OPEN_MEMORY_LOCKS: std::sync::OnceLock<parking_lot::Mutex<MemoryLockMap>> =
    std::sync::OnceLock::new();

impl MemoryStore {
    /// `data_dir` 为工作区数据根目录（与 Store 共用，但各自分集合）
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = data_dir.as_ref().to_path_buf();
        let db = FsDb::open(&dir)?;
        let canonical = db.root().canonicalize()?;
        let (write_lock, admission_closed): (SharedMemoryLock, _) = {
            let mut locks = OPEN_MEMORY_LOCKS
                .get_or_init(parking_lot::Mutex::default)
                .lock();
            locks.retain(|_, value| {
                value.lock.strong_count() > 0 || value.admission_closed.load(Ordering::Acquire)
            });
            if let Some(value) = locks.get(&canonical) {
                let lock = value
                    .lock
                    .upgrade()
                    .unwrap_or_else(|| std::sync::Arc::new(parking_lot::Mutex::new(())));
                let admission_closed = value.admission_closed.clone();
                locks.insert(
                    canonical,
                    OpenMemory {
                        lock: std::sync::Arc::downgrade(&lock),
                        admission_closed: admission_closed.clone(),
                    },
                );
                (lock, admission_closed)
            } else {
                let lock = std::sync::Arc::new(parking_lot::Mutex::new(()));
                let admission_closed = std::sync::Arc::new(AtomicBool::new(false));
                locks.insert(
                    canonical,
                    OpenMemory {
                        lock: std::sync::Arc::downgrade(&lock),
                        admission_closed: admission_closed.clone(),
                    },
                );
                (lock, admission_closed)
            }
        };
        Ok(MemoryStore {
            db,
            dir,
            write_lock,
            admission_closed,
            #[cfg(test)]
            fail_content_at: parking_lot::Mutex::new(None),
        })
    }

    pub fn root(&self) -> String {
        self.dir.display().to_string()
    }

    // ---------------- 写入 ----------------

    /// 条目标题/正文长度上限（字符）：记忆条目是检索单元而非文档仓库——
    /// 正文会原文进入 memory.md 渲染、召回注入与工具回灌，超长条目会撑爆
    /// 浅层视图与提示预算。超长内容应落工作区文件，条目正文只留要点与文件引用。
    pub(crate) const TITLE_CAP_CHARS: usize = 200;
    pub(crate) const BODY_CAP_CHARS: usize = 8000;

    /// 记住一条：按内容哈希去重（组维度隔离，同内容跨组各自成条）；重复命中则提升重要性/置信度并刷新时间
    pub fn remember(&self, draft: &MemoryDraft) -> Result<MemoryEntry> {
        self.remember_checked(draft, &|| Ok(()))
    }

    pub(crate) fn remember_checked(
        &self,
        draft: &MemoryDraft,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<MemoryEntry> {
        // 写路径全程持锁：查哈希与写哈希/写条目必须原子，否则并发同内容去重失效（见 write_lock 注释）
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        check()?;
        // 长度钳制与空白规整先行：哈希必须对「实际落库的内容」计算——
        // 若先按原文算哈希、落库前才截断，同内容二次写入仍命中，但条目正文与哈希语义脱钩
        let title = cap_chars(draft.title.trim(), Self::TITLE_CAP_CHARS);
        let body = cap_chars(draft.body.trim(), Self::BODY_CAP_CHARS);
        Self::validate_content(&title, &body)?;
        let domain = graph::GraphDomain::from_draft(draft);
        domain.validate()?;
        let learning = draft.learning_source_scope.is_some()
            || is_learning_source_ref(draft.source_ref.as_deref());
        let hash = graph_content_hash_for_entry(
            &title,
            &body,
            &domain,
            draft.learning_source_scope.as_ref(),
            draft.source_ref.as_deref(),
        )?;
        let legacy_hash = content_hash(&title, &body, draft.group_id.as_deref());
        let now = now_iso();

        let existing = match self.hash_lookup(&hash)? {
            Some(id) => Some(id),
            None if !learning => self.hash_lookup(&legacy_hash)?,
            None => None,
        };
        if let Some(existing_id) = existing {
            if let Some(mut entry) = self.get_entry(&existing_id)? {
                if graph::GraphDomain::from_legacy(&entry) == domain
                    && entry.title == title
                    && entry.body == body
                    && entry.learning_source_scope == draft.learning_source_scope
                    && entry.is_learning() == learning
                    && (!learning || entry.source_ref == draft.source_ref)
                {
                    self.history_locked(&entry.id)?;
                    entry.importance = (entry.importance + 0.08).min(1.0);
                    entry.confidence = entry.confidence.max(draft.confidence.clamp(0.0, 1.0));
                    entry.updated_at = now;
                    entry.access_count = entry.access_count.saturating_add(1);
                    // 晋升来源/登记在哈希读取期间可能失效；在首次耐久写前再次核验，
                    // 不让已撤销的候选借去重命中更新既有记忆。
                    // 内容哈希不变，先修复索引；无新版本也必须确认文档替换耐久，
                    // 否则候选转正不能以普通 put 的未同步结果声称成功。
                    self.db
                        .put(HASH_INDEX, &hash, &serde_json::json!(entry.id))?;
                    self.commit_refresh_locked(&entry, check)?;
                    return Ok(entry);
                }
            }
        }

        let entry = MemoryEntry {
            id: new_id(),
            kind: draft.kind,
            scope: draft.scope.clone(),
            project_id: draft.project_id.clone(),
            session_id: draft.session_id.clone(),
            agent_id: draft.agent_id.clone(),
            group_id: draft.group_id.clone(),
            title,
            body,
            tags: draft.tags.clone(),
            importance: draft.importance.clamp(0.0, 1.0),
            confidence: draft.confidence.clamp(0.0, 1.0),
            pinned: false,
            source_ref: draft.source_ref.clone(),
            learning_source_scope: draft.learning_source_scope.clone(),
            created_at: now.clone(),
            updated_at: now,
            last_accessed_at: None,
            access_count: 0,
            version: 1,
            embedding: None,
            model_embeddings: Default::default(),
        };
        let prepared = self.prepare_history_locked(None, &entry, "created")?;
        // 先准备可重建索引；正文发布前必须耐久追加历史。
        // 索引失败只留下惰性引用；进入版本提交后任何失败均按可能部分提交关闩。
        self.db
            .put(HASH_INDEX, &hash, &serde_json::json!(entry.id))?;
        self.index_entry(&entry)?;
        // 与技能原子替换前的复核同口径：只在来源仍可核验时提交条目文档。
        self.commit_content_locked(&entry, prepared, "created", check)?;
        Ok(entry)
    }

    pub(crate) fn save_entry(&self, entry: &MemoryEntry) -> Result<()> {
        self.ensure_content_available()?;
        self.db.put(ENTRIES, &entry.id, entry)
    }

    // ---------------- 版本链（capability-parity 6.5，spec: agent-learning-loop「受控写入和版本回滚」） ----------------

    /// 版本历史（旧→新）。条目已被遗忘时历史仍在——遗忘是可审计、可撤销的状态，不是抹除。
    pub fn history(&self, id: &str) -> Result<Vec<MemoryHistoryRow>> {
        let _guard = self.write_lock.lock();
        self.history_locked(id)
    }

    pub fn history_snapshot(&self, id: &str) -> Result<MemoryHistorySnapshot> {
        let _guard = self.write_lock.lock();
        let versions = self.history_locked(id)?;
        let current = self.get_entry(id)?;
        let forgotten = if current.is_none() {
            self.db.get(TOMBSTONES, id)?
        } else {
            None
        };
        Ok(MemoryHistorySnapshot {
            versions,
            current,
            forgotten,
        })
    }

    /// 调用方已持有同根记忆协调锁；不得从这里再次进入公开 history。
    pub(super) fn history_locked(&self, id: &str) -> Result<Vec<MemoryHistoryRow>> {
        self.ensure_content_available()?;
        let rows: Vec<MemoryHistoryRow> =
            self.db
                .read_lines_complete_bounded(HISTORY, id, MAX_MEMORY_HISTORY_BYTES)?;
        let current = self.get_entry(id)?;
        let forgotten = if current.is_none() {
            self.db.get::<MemoryEntry>(TOMBSTONES, id)?
        } else {
            None
        };
        if current.is_some() {
            anyhow::ensure!(
                self.db.get::<MemoryEntry>(TOMBSTONES, id)?.is_none(),
                "记忆条目与遗忘墓碑同时存在"
            );
        }
        match current.as_ref().or(forgotten.as_ref()) {
            Some(base) => {
                anyhow::ensure!(base.id == id, "记忆墓碑存储键与条目身份不符");
                base.validate_history_rows(&rows)?;
                if current.is_some() {
                    anyhow::ensure!(
                        rows.last().is_none_or(|row| row.change != "forgotten"),
                        "当前条目历史仍处于遗忘终态"
                    );
                } else {
                    anyhow::ensure!(
                        rows.last().is_some_and(|row| row.change == "forgotten"),
                        "遗忘墓碑缺少完整终态历史"
                    );
                }
            }
            None => anyhow::ensure!(rows.is_empty(), "孤立记忆历史缺少当前条目或遗忘墓碑"),
        }
        Ok(rows)
    }

    /// 编辑内容的校验（格式/越界）：通过才允许进入版本化写入。返回具体拒绝原因。
    fn validate_content(title: &str, body: &str) -> Result<()> {
        anyhow::ensure!(!title.trim().is_empty(), "title 不能为空");
        anyhow::ensure!(!body.trim().is_empty(), "body 不能为空");
        Ok(())
    }

    /// 版本化内容更新：校验 → 归档当前版本 → 写新版本（version+1）。
    /// 任何校验失败都发生在落盘之前，旧版本保持不变、不留半成品。
    /// `reason` 进历史行（`updated` = 用户/工具编辑；`rolled_back` / `restored` 由回滚与
    /// 撤销遗忘传入），`changed_at` 取当前时间。
    pub(crate) fn update_versioned(
        &self,
        id: &str,
        title: Option<&str>,
        body: Option<&str>,
        tags: Option<Vec<String>>,
        kind: Option<&MemoryKind>,
        reason: &str,
    ) -> Result<Option<MemoryEntry>> {
        let _guard = self.write_lock.lock();
        let Some(mut e) = self.get_entry_verified_locked(id)? else {
            return Ok(None);
        };
        // ---- 1. 校验：全部在改动任何持久状态之前完成 ----
        let new_title = match title {
            Some(t) => cap_chars(t.trim(), Self::TITLE_CAP_CHARS),
            None => e.title.clone(),
        };
        let new_body = match body {
            Some(b) => cap_chars(b.trim(), Self::BODY_CAP_CHARS),
            None => e.body.clone(),
        };
        Self::validate_content(&new_title, &new_body)?;
        let new_kind = match kind {
            Some(k) => *k,
            None => e.kind,
        };
        let new_tags = tags.unwrap_or_else(|| e.tags.clone());
        let domain = graph::GraphDomain::from_legacy(&e);
        let old_hash = graph_content_hash_for_entry(
            &e.title,
            &e.body,
            &domain,
            e.learning_source_scope.as_ref(),
            e.source_ref.as_deref(),
        )?;
        let old_legacy_hash = content_hash(&e.title, &e.body, e.group_id.as_deref());
        let new_hash = graph_content_hash_for_entry(
            &new_title,
            &new_body,
            &domain,
            e.learning_source_scope.as_ref(),
            e.source_ref.as_deref(),
        )?;
        if new_hash != old_hash {
            // 与其它条目撞内容哈希时拒绝：覆盖会让对方失去去重索引，remember 语义随之漂移
            if let Some(other) = self.hash_lookup(&new_hash)? {
                if other != id {
                    anyhow::bail!("已存在相同内容的记忆条目：{other}");
                }
            }
            self.check_legacy_hash_collision(&new_title, &new_body, &e)?;
        }
        // ---- 2. 内容与元数据都没变：不升版、不写历史（没有变更就没有变更记录）----
        let content_changed = new_hash != old_hash;
        if !content_changed && new_tags == e.tags && new_kind == e.kind {
            return Ok(Some(e));
        }
        // ---- 3. 写新版本（version+1）并记一行历史 ----
        // 不变量：历史里每个版本号恰好一行，行内存该版本的内容；`change` 说明这一版怎么来的。
        // 旧版本的内容已在它自己那一行里，这里不重复归档。
        let old_version = e.version_label();
        let new_version = old_version.checked_add(1).context("记忆版本耗尽")?;
        let base = e.clone();
        // 先清旧内容的倒排项——unindex_entry 按条目「当前」title/body/tags 取词项，
        // 必须在字段被覆盖之前调用。先覆盖再 unindex 删的是新词项（此刻还不存在），
        // 旧词项会永久留在索引里：编辑过的记忆仍会被旧内容的关键词召回（过期内容回流）。
        e.title = new_title;
        e.body = new_body;
        e.tags = new_tags;
        e.kind = new_kind;
        e.version = new_version;
        e.updated_at = now_iso();
        let prepared = self.prepare_history_locked(Some(&base), &e, reason)?;
        self.unindex_entry(&base)?;
        if content_changed {
            // 哈希迁移：内容变了去重键跟着变
            e.embedding = None;
            e.model_embeddings.clear();
            self.db.delete(HASH_INDEX, &old_hash)?;
            self.remove_legacy_hash(&e.id, &old_legacy_hash)?;
            self.db
                .put(HASH_INDEX, &new_hash, &serde_json::json!(e.id))?;
        }
        self.index_entry(&e)?;
        self.commit_content_locked(&e, prepared, reason, &|| Ok(()))?;
        Ok(Some(e))
    }

    pub(crate) fn get_entry(&self, id: &str) -> Result<Option<MemoryEntry>> {
        self.ensure_content_available()?;
        let entry: Option<MemoryEntry> = self.db.get(ENTRIES, id)?;
        anyhow::ensure!(
            entry.as_ref().is_none_or(|entry| entry.id == id),
            "记忆存储键与条目身份不符"
        );
        Ok(entry)
    }

    /// 已持有记忆锁的图/内容路径使用；同锁核验历史，不重入公开读接口。
    pub(super) fn get_entry_verified_locked(&self, id: &str) -> Result<Option<MemoryEntry>> {
        self.history_locked(id)?;
        self.get_entry(id)
    }

    /// 对外正文读取和版本提交串行，不能暴露历史/墓碑/条目尚未收束的中间态。
    pub fn get_entry_public(&self, id: &str) -> Result<Option<MemoryEntry>> {
        let _guard = self.write_lock.lock();
        self.get_entry_verified_locked(id)
    }

    pub(crate) fn hash_lookup(&self, hash: &str) -> Result<Option<String>> {
        self.ensure_content_available()?;
        let v: Option<serde_json::Value> = self.db.get(HASH_INDEX, hash)?;
        Ok(v.and_then(|x| x.as_str().map(|s| s.to_string())))
    }

    fn remove_legacy_hash(&self, id: &str, hash: &str) -> Result<()> {
        if self.hash_lookup(hash)?.as_deref() == Some(id) {
            self.db.delete(HASH_INDEX, hash)?;
        }
        Ok(())
    }
    fn check_legacy_hash_collision(
        &self,
        title: &str,
        body: &str,
        entry: &MemoryEntry,
    ) -> Result<()> {
        if let Some(id) = self.hash_lookup(&content_hash(title, body, entry.group_id.as_deref()))? {
            if let Some(other) = self.get_entry(&id)? {
                anyhow::ensure!(
                    id == entry.id
                        || graph::GraphDomain::from_legacy(&other)
                            != graph::GraphDomain::from_legacy(entry)
                        || other.learning_source_scope != entry.learning_source_scope
                        || (entry.is_learning() && other.source_ref != entry.source_ref),
                    "同一权限域已存在相同内容的记忆条目"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn index_entry(&self, entry: &MemoryEntry) -> Result<()> {
        let mut terms: std::collections::HashMap<String, f64> = Default::default();
        let text = format!("{} {} {}", entry.title, entry.body, entry.tags.join(" "));
        for t in tokens(&text) {
            let w = if entry.title.to_lowercase().contains(&t) {
                3.0
            } else {
                1.0
            };
            *terms.entry(t).or_insert(0.0) += w;
        }
        for (term, weight) in terms {
            let id = entry.id.clone();
            self.db
                .with_bucket_map::<Vec<(String, f64)>, _>(TERMS, &term, |term, map| {
                    let list = map.entry(term.to_string()).or_default();
                    if let Some(slot) = list.iter_mut().find(|(eid, _)| *eid == id) {
                        slot.1 = weight;
                    } else {
                        list.push((id.clone(), weight));
                    }
                })?;
        }
        Ok(())
    }

    pub(crate) fn unindex_entry(&self, entry: &MemoryEntry) -> Result<()> {
        let text = format!("{} {} {}", entry.title, entry.body, entry.tags.join(" "));
        let mut seen = std::collections::HashSet::new();
        for t in tokens(&text) {
            if !seen.insert(t.clone()) {
                continue;
            }
            let id = entry.id.clone();
            self.db
                .with_bucket_map::<Vec<(String, f64)>, _>(TERMS, &t, |term, map| {
                    if let Some(list) = map.get_mut(term) {
                        list.retain(|(eid, _)| *eid != id);
                    }
                })?;
        }
        Ok(())
    }

    pub fn pin(&self, id: &str, pinned: bool) -> Result<()> {
        // 读-改-写条目，与 remember 的命中提升同口径串行，避免字段更新互相覆盖
        let _guard = self.write_lock.lock();
        if let Some(mut e) = self.get_entry_verified_locked(id)? {
            e.pinned = pinned;
            e.updated_at = now_iso();
            self.save_entry(&e)?;
        }
        Ok(())
    }

    /// 条目编辑（assistant-parity T3）：title/body/tags/kind 可改。
    /// capability-parity 6.5 起走版本化写入（见 [`Self::update_versioned`]）：校验通过才
    /// 归档旧版本并升版；校验失败旧版本不变。
    pub fn update(
        &self,
        id: &str,
        title: Option<&str>,
        body: Option<&str>,
        tags: Option<Vec<String>>,
        kind: Option<&str>,
    ) -> Result<Option<MemoryEntry>> {
        let kind = match kind {
            Some(k) => Some(
                crate::memory::MemoryKind::parse(k)
                    .ok_or_else(|| anyhow::anyhow!("未知记忆类型：{k}"))?,
            ),
            None => None,
        };
        self.update_versioned(id, title, body, tags, kind.as_ref(), "updated")
    }

    /// 遗忘一条记忆——留痕可撤销（spec「删除状态在后续会话生效并可审计」）：
    /// 被遗忘时的内容先记入历史（版本号继续 +1，`change=forgotten`），再移除条目、
    /// 倒排与哈希索引。遗忘后条目立即从召回、列表与 memory.md 消失；历史保留，
    /// [`Self::restore`] 可撤销，[`Self::rollback`] 可恢复任一历史版本。
    pub fn forget(&self, id: &str) -> Result<()> {
        // 与 remember 互斥：防止「forget 删哈希 → remember 按同哈希新建 → forget 删旧条目」
        // 交错后留下孤儿哈希/悬空索引
        let _guard = self.write_lock.lock();
        self.history_locked(id)?;
        if let Some(mut e) = self.get_entry(id)? {
            let forgotten_version = e.version_label().checked_add(1).context("记忆版本耗尽")?;
            let base = e.clone();
            e.version = forgotten_version;
            e.updated_at = now_iso();
            let prepared = self.prepare_history_locked(Some(&base), &e, "forgotten")?;
            self.unindex_entry(&base)?;
            let hash = graph_content_hash_for_entry(
                &e.title,
                &e.body,
                &graph::GraphDomain::from_legacy(&e),
                e.learning_source_scope.as_ref(),
                e.source_ref.as_deref(),
            )?;
            self.remove_legacy_hash(id, &hash)?;
            self.remove_legacy_hash(id, &content_hash(&e.title, &e.body, e.group_id.as_deref()))?;
            // 墓碑：保留条目的归属与统计字段（scope/session/agent/group/source_ref/
            // created_at/importance/confidence/pinned）——历史行只存内容，撤销遗忘时
            // 要靠它把条目恢复成原来的归属，否则恢复出来的记忆会「换了主人」。
            // 墓碑不参与任何读取路径（召回/列表/渲染/统计只读 ENTRIES）。
            self.commit_content_locked(&e, prepared, "forgotten", &|| Ok(()))?;
        }
        Ok(())
    }

    /// 墓碑是否存在（条目已遗忘且可撤销）。条目仍存在时为 false。
    pub fn is_forgotten(&self, id: &str) -> Result<bool> {
        let _guard = self.write_lock.lock();
        self.history_locked(id)?;
        Ok(self.get_entry(id)?.is_none() && self.db.exists(TOMBSTONES, id)?)
    }

    /// 已遗忘（可撤销）的条目清单：遗忘时间倒序（`updated_at` 为秒级精度，同秒内按 id）。
    /// 墓碑保留条目的归属与统计字段，所以这里读出来就是遗忘当时的完整条目——
    /// 治理面据此提供「撤销遗忘」入口（否则条目从列表消失后用户无处可点）。
    /// 墓碑与条目互斥；不把正文读取错误或版本冲突吞成「已遗忘」。
    pub fn list_forgotten(&self) -> Result<Vec<MemoryEntry>> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let mut rows: Vec<MemoryEntry> = self.db.list(TOMBSTONES)?;
        for entry in &rows {
            self.history_locked(&entry.id)?;
        }
        // updated_at 是秒级 ISO 串，同秒内遗忘的多条靠它分不出先后——用 id 作平局裁决，
        // 保证清单顺序确定（同一数据每次读出来一样），不会随底层 map 迭代序漂移。
        rows.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(rows)
    }

    /// 按历史行重建条目：保留 `base` 的全部归属与统计字段（scope/session/agent/group/
    /// source_ref/created_at/importance/confidence/pinned/access_count），内容取历史行，
    /// 版本号 = 历史最大版本 + 1（单调递增，不倒退）。调用方持有写锁。
    /// `base` = 当前条目（回滚）或墓碑（撤销遗忘）。
    fn materialize(
        &self,
        base: &MemoryEntry,
        row: &MemoryHistoryRow,
        change: &str,
    ) -> Result<MemoryEntry> {
        Self::validate_content(&row.title, &row.body)?;
        let max_version = self
            .history_locked(&base.id)?
            .iter()
            .map(|r| r.version)
            .max()
            .unwrap_or(0);
        let mut e = base.clone();
        base.validate_history_binding_row(row)?;
        e.title = row.title.clone();
        e.body = row.body.clone();
        e.tags = row.tags.clone();
        e.kind = row.kind;
        e.version = max_version
            .max(base.version_label())
            .checked_add(1)
            .context("记忆版本耗尽")?;
        e.updated_at = now_iso();
        e.embedding = None;
        e.model_embeddings.clear();
        let new_hash = graph_content_hash_for_entry(
            &e.title,
            &e.body,
            &graph::GraphDomain::from_legacy(&e),
            e.learning_source_scope.as_ref(),
            e.source_ref.as_deref(),
        )?;
        if let Some(other) = self.hash_lookup(&new_hash)? {
            if other != e.id {
                anyhow::bail!("已存在相同内容的记忆条目：{other}");
            }
        }
        self.check_legacy_hash_collision(&e.title, &e.body, &e)?;
        let prepared = self.prepare_history_locked(Some(base), &e, change)?;
        // 旧内容的哈希与倒排项必须清掉（条目当前不存在时哈希已在遗忘时删除，删除不存在的键是 no-op）
        self.unindex_entry(base)?;
        self.db.delete(
            HASH_INDEX,
            &graph_content_hash_for_entry(
                &base.title,
                &base.body,
                &graph::GraphDomain::from_legacy(base),
                base.learning_source_scope.as_ref(),
                base.source_ref.as_deref(),
            )?,
        )?;
        self.remove_legacy_hash(
            &base.id,
            &content_hash(&base.title, &base.body, base.group_id.as_deref()),
        )?;
        self.db
            .put(HASH_INDEX, &new_hash, &serde_json::json!(e.id))?;
        self.index_entry(&e)?;
        self.commit_content_locked(&e, prepared, change, &|| Ok(()))?;
        Ok(e)
    }

    /// 回滚到历史版本：该版本的内容经同一校验后成为新版本行（version 继续
    /// 单调递增——回滚不是倒退版本号，是「以旧内容写新版本」，审计链不断）。
    pub fn rollback(&self, id: &str, to_version: u64) -> Result<MemoryEntry> {
        let _guard = self.write_lock.lock();
        let base = self.get_entry(id)?.with_context(|| {
            format!("记忆条目不存在: {id}（已遗忘的条目请用 restore 撤销遗忘）")
        })?;
        let history = self.history_locked(id)?;
        let row = history
            .iter()
            .find(|r| r.is_content_version() && r.version == to_version)
            .with_context(|| format!("历史版本不存在：{id} v{to_version}"))?
            .clone();
        self.materialize(&base, &row, "rolled_back")
    }

    /// 撤销遗忘：条目已不存在且历史末行为遗忘标记时，以被遗忘时的内容重建条目
    /// （版本号接着走，`change=restored`）。条目仍存在或历史里没有遗忘标记时拒绝。
    pub fn restore(&self, id: &str) -> Result<MemoryEntry> {
        let _guard = self.write_lock.lock();
        anyhow::ensure!(
            self.get_entry(id)?.is_none(),
            "记忆条目仍存在，无需撤销遗忘：{id}"
        );
        let history = self.history_locked(id)?;
        let last = history
            .last()
            .with_context(|| format!("记忆条目不存在: {id}"))?;
        anyhow::ensure!(
            last.change == "forgotten",
            "记忆条目 {id} 未被遗忘，无可撤销的遗忘"
        );
        let tomb = self
            .db
            .get::<MemoryEntry>(TOMBSTONES, id)?
            .with_context(|| format!("记忆条目不存在: {id}（无遗忘记录）"))?;
        self.materialize(&tomb, last, "restored")
    }

    pub fn link(&self, from: &str, to: &str, relation: &str) -> Result<()> {
        let _guard = self.write_lock.lock();
        self.graph_link_material_sources_locked(None, from, to, relation)
    }

    /// 材料图是唯一可写事实源；旧LINKS仅兼容读取，不能复活图治理的墓碑。
    pub fn links_of(&self, id: &str) -> Result<Vec<serde_json::Value>> {
        let _guard = self.write_lock.lock();
        self.links_of_locked(id)
    }

    pub(super) fn links_of_locked(&self, id: &str) -> Result<Vec<serde_json::Value>> {
        self.graph_material_links_locked(None, id)
    }

    /// 全量重建倒排索引（索引可随时重建，docs/08 §6）
    pub fn reindex(&self) -> Result<usize> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let entries: Vec<MemoryEntry> = self.db.list(ENTRIES)?;
        for entry in &entries {
            self.history_locked(&entry.id)?;
        }
        self.db.clear_buckets(TERMS)?;
        for e in &entries {
            self.index_entry(e)?;
        }
        Ok(entries.len())
    }

    /// 全量条目读取（组改 id 的引用清扫用，group-id-migration）
    pub fn entries_public(&self) -> Result<Vec<MemoryEntry>> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let entries: Vec<MemoryEntry> = self.db.list(ENTRIES)?;
        for entry in &entries {
            self.history_locked(&entry.id)?;
        }
        Ok(entries)
    }

    /// 记忆条目组归属改写（组改 id 的引用清扫）：只改 group_id 并重建倒排索引，
    /// 不动内容/时间戳/统计。写路径持锁（与 remember/decay 同口径）。
    pub fn retag_group(&self, id: &str, new_group: &str) -> Result<()> {
        let _guard = self.write_lock.lock();
        let mut e = self
            .get_entry_verified_locked(id)?
            .with_context(|| format!("记忆条目不存在: {id}"))?;
        let old_hash = graph_content_hash_for_entry(
            &e.title,
            &e.body,
            &graph::GraphDomain::from_legacy(&e),
            e.learning_source_scope.as_ref(),
            e.source_ref.as_deref(),
        )?;
        let old_legacy_hash = content_hash(&e.title, &e.body, e.group_id.as_deref());
        e.group_id = Some(new_group.to_string());
        let new_domain = graph::GraphDomain::from_legacy(&e);
        new_domain.validate()?;
        let new_hash = graph_content_hash_for_entry(
            &e.title,
            &e.body,
            &new_domain,
            e.learning_source_scope.as_ref(),
            e.source_ref.as_deref(),
        )?;
        if let Some(other) = self.hash_lookup(&new_hash)? {
            anyhow::ensure!(other == id, "目标组中已有同域同内容记忆，须先显式处理冲突");
        }
        self.check_legacy_hash_collision(&e.title, &e.body, &e)?;
        self.save_entry(&e)?;
        if old_hash != new_hash {
            self.remove_legacy_hash(id, &old_hash)?;
        }
        self.remove_legacy_hash(id, &old_legacy_hash)?;
        self.db.put(HASH_INDEX, &new_hash, &serde_json::json!(id))?;
        self.index_entry(&e)?;
        Ok(())
    }

    /// 时间衰减（固定项豁免），下限 floor。
    /// 衰减数学收敛在 [`decay_factor`]/[`decayed_importance`] 两个纯函数里，边界行为有单测锁定。
    pub fn decay(&self, half_life_days: f64, floor: f64) -> Result<usize> {
        self.decay_filtered(half_life_days, floor, None, None)
    }

    pub fn decay_filtered(
        &self,
        half_life_days: f64,
        floor: f64,
        group: Option<&str>,
        agent: Option<&str>,
    ) -> Result<usize> {
        // 整轮持写锁：衰减是「读全部条目 → 逐条改写」的维护操作，
        // 与 remember 的命中提升并发时会互相覆盖 importance
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let entries: Vec<MemoryEntry> = self.db.list(ENTRIES)?;
        let mut changed = 0;
        for mut e in entries {
            if group.is_some_and(|g| e.group_id.as_deref().is_some_and(|id| id != g))
                || agent.is_some_and(|a| e.agent_id.as_deref().is_some_and(|id| id != a))
            {
                continue;
            }
            if e.pinned {
                continue;
            }
            self.history_locked(&e.id)?;
            let next =
                decayed_importance(e.importance, age_days(&e.updated_at), half_life_days, floor);
            if (next - e.importance).abs() > 1e-6 {
                e.importance = next;
                self.save_entry(&e)?;
                changed += 1;
            }
        }
        Ok(changed)
    }

    // ---------------- 检索 ----------------

    /// 回填条目语义向量（写入路径异步补嵌）
    pub fn set_embedding(&self, id: &str, embedding: Vec<f32>) -> Result<()> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        let Some(mut e) = self.get_entry_verified_locked(id)? else {
            return Ok(());
        };
        if e.embedding.is_none() {
            e.embedding = Some(embedding);
            let _ = self.save_entry(&e);
        }
        Ok(())
    }

    pub fn set_model_embedding(&self, id: &str, model: &str, vector: Vec<f32>) -> Result<()> {
        let _guard = self.write_lock.lock();
        self.ensure_content_available()?;
        if let Some(mut entry) = self.get_entry_verified_locked(id)? {
            entry.model_embeddings.insert(model.to_string(), vector);
            self.save_entry(&entry)?;
        }
        Ok(())
    }

    /// 余弦相似度（任一为空返回 None）
    pub(crate) fn cosine(a: &[f32], b: &[f32]) -> Option<f64> {
        if a.is_empty()
            || b.is_empty()
            || a.len() != b.len()
            || a.iter().chain(b).any(|value| !value.is_finite())
        {
            return None;
        }
        let n = a.len().min(b.len());
        let (mut dot, mut na, mut nb) = (0f64, 0f64, 0f64);
        for i in 0..n {
            dot += a[i] as f64 * b[i] as f64;
            na += (a[i] as f64).powi(2);
            nb += (b[i] as f64).powi(2);
        }
        if na == 0.0 || nb == 0.0 {
            return None;
        }
        Some(dot / (na.sqrt() * nb.sqrt()))
    }
}
