//! 平级组显式创建、类型快照与运行租约。不以primary或汇报者充当组owner。
use super::*;
use crate::types::GroupType;

pub struct GroupRunLease {
    runs: std::sync::Arc<parking_lot::Mutex<HashMap<String, usize>>>,
    group: String,
}
impl Drop for GroupRunLease {
    fn drop(&mut self) {
        let mut runs = self.runs.lock();
        if let Some(count) = runs.get_mut(&self.group) {
            if *count != usize::MAX {
                *count = count.saturating_sub(1);
            }
        }
    }
}

impl LocalRegistry {
    /// 与类型转换/执行一致的锁顺序；失去提交确认后普通设置也不能覆盖磁盘上的未知类型。
    pub(super) fn group_mutation_guard(
        &self,
        gid: &str,
    ) -> anyhow::Result<parking_lot::MutexGuard<'_, HashMap<String, usize>>> {
        let runs = self.group_runs.lock();
        anyhow::ensure!(
            runs.get(gid).copied().unwrap_or(0) != usize::MAX,
            "组存储提交待核验，禁止普通编辑清除未知状态；须离线核验后显式重开宿主"
        );
        Ok(runs)
    }
    pub(crate) fn convert_group_type(
        &self,
        gid: &str,
        expected: GroupType,
        kind: GroupType,
        primary: Option<String>,
        freeze_sessions: impl FnOnce(&GroupMeta) -> anyhow::Result<()>,
    ) -> anyhow::Result<GroupMeta> {
        use std::io::Write;
        let coordination = self.learning_mutation_lock()?;
        let _mutation = coordination.lock();
        anyhow::ensure!(cfg!(unix), "平级组类型转换暂只支持POSIX耐久宿主");
        let mut runs = self.group_runs.lock();
        anyhow::ensure!(
            runs.get(gid).copied().unwrap_or(0) == 0,
            "组运行中或存储待核验，不能转换类型"
        );
        let mut groups = self.groups.write();
        let group = groups.get_mut(gid).context("组不存在")?;
        anyhow::ensure!(
            !group.meta.builtin && group.meta.group_type == expected && expected != kind,
            "类型已变化、未变化或内置组不能转换"
        );
        let mut meta = group.meta.clone();
        meta.group_type = kind;
        meta.primary = primary;
        meta.self_optimize = None;
        meta.validate_members(&group.defs.values().cloned().collect::<Vec<_>>())?;
        if kind == GroupType::Hierarchical {
            anyhow::ensure!(
                meta.primary
                    .as_ref()
                    .is_some_and(|primary| group.defs.contains_key(primary)),
                "转层级组须明确选择现存primary"
            );
        }
        freeze_sessions(&group.meta)?;
        for id in group.defs.keys() {
            self.retire_learning_registration_locked(gid, Some(&group.meta.created_at), id)?;
        }
        let write = (|| -> anyhow::Result<()> {
            let temporary = group
                .dir
                .join(format!(".group-type-{}.tmp", crate::types::new_id()));
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec_pretty(&meta)?)?;
            file.sync_all()?;
            std::fs::rename(temporary, group.dir.join("group.json"))?;
            std::fs::File::open(&group.dir)?.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write {
            runs.insert(gid.into(), usize::MAX);
            anyhow::bail!("组类型提交未确认，关闭该组执行及转换准入；禁止自动重放：{error}");
        }
        group.meta = meta.clone();
        Ok(meta)
    }
    /// 持读锁发布会话：类型转换不能夹在元数据读取与会话落盘之间。
    pub(crate) fn with_group_type<T>(
        &self,
        target: &str,
        create: impl FnOnce(Option<GroupMeta>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        if let Some(single) = target.strip_prefix("single:") {
            anyhow::ensure!(self.single_exists(single), "智能体不存在");
            return create(None);
        }
        let _admission = self.group_mutation_guard(target)?;
        let groups = self.groups.read();
        let group = groups.get(target).context("组不存在")?;
        create(Some(group.meta.clone()))
    }

    pub(crate) fn begin_group_run(
        &self,
        target: &str,
        kind: GroupType,
        snapshot: Option<&GroupMeta>,
    ) -> anyhow::Result<Option<GroupRunLease>> {
        if let Some(single) = target.strip_prefix("single:") {
            anyhow::ensure!(
                kind == GroupType::Hierarchical && self.single_exists(single),
                "原单智能体不存在或类型不符"
            );
            return Ok(None);
        }
        let mut runs = self.group_runs.lock();
        let groups = self.groups.read();
        let group = groups
            .get(target)
            .context("原会话的组不存在，不能回落其他组")?;
        let meta = snapshot.unwrap_or(&group.meta);
        anyhow::ensure!(
            meta.id == target && meta.group_type == kind,
            "组类型与会话冻结类型不同，须显式创建新会话"
        );
        meta.validate_members(&group.defs.values().cloned().collect::<Vec<_>>())?;
        if kind == GroupType::Hierarchical {
            anyhow::ensure!(
                meta.primary
                    .as_ref()
                    .is_none_or(|primary| group.defs.contains_key(primary)),
                "原会话primary已不存在，不能自动换人"
            );
        }
        let count = runs.entry(target.into()).or_default();
        *count = count.checked_add(1).context("组活动计数耗尽")?;
        Ok(Some(GroupRunLease {
            runs: self.group_runs.clone(),
            group: target.into(),
        }))
    }

    /// 不发布半个peer组。校验全部成员后在未登记的暂存目录组装，再一次发布。
    pub fn create_peer_group(
        &self,
        id: Option<String>,
        name: &str,
        description: &str,
        members: Vec<AgentDefinition>,
        prompts: &serde_json::Map<String, serde_json::Value>,
    ) -> anyhow::Result<GroupMeta> {
        let gid = id.unwrap_or_else(|| format!("g-{}", &crate::types::new_id()[..8]));
        anyhow::ensure!(
            valid_id(&gid) && !name.trim().is_empty(),
            "非法组id或空组名"
        );
        let meta = GroupMeta {
            group_type: GroupType::Peer,
            id: gid.clone(),
            name: name.trim().into(),
            description: description.trim().into(),
            primary: None,
            workspace: None,
            model: None,
            model_routing: None,
            capabilities: None,
            self_optimize: None,
            builtin: false,
            created_at: crate::types::now_iso(),
        };
        self.publish_peer_group(meta, members, prompts)
    }

    pub(super) fn publish_peer_group(
        &self,
        meta: GroupMeta,
        mut members: Vec<AgentDefinition>,
        prompts: &serde_json::Map<String, serde_json::Value>,
    ) -> anyhow::Result<GroupMeta> {
        let coordination = self.learning_mutation_lock()?;
        let _mutation = coordination.lock();
        anyhow::ensure!(cfg!(unix), "平级组发布暂只支持POSIX耐久宿主");
        meta.validate_members(&members)?;
        anyhow::ensure!(
            valid_id(&meta.id) && meta.group_type == GroupType::Peer && members.len() <= 64,
            "平级编成无效或超过64成员"
        );
        for member in &members {
            Self::validate_identifier(&member.identifier)?;
            anyhow::ensure!(
                !member.name.trim().is_empty() && !member.description.trim().is_empty(),
                "成员名称/职责不能为空"
            );
        }
        let mut runs = self.group_mutation_guard(&meta.id)?;
        let mut groups = self.groups.write();
        let final_dir = self.dir.join("groups").join(&meta.id);
        anyhow::ensure!(
            !groups.contains_key(&meta.id) && !final_dir.exists(),
            "组或目录已存在"
        );
        let staging = self
            .dir
            .join(format!(".peer-staging-{}", crate::types::new_id()));
        std::fs::create_dir(&staging)?;
        // 故障保留未发布目录供人工核验；不递归删除可能已被外部修改的路径。
        std::fs::create_dir(staging.join("agents"))?;
        let durable_file = |path: PathBuf, bytes: &[u8]| -> anyhow::Result<()> {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        };
        for member in &mut members {
            let prompt = prompts.get(&member.prompt_file).and_then(|value| value.as_str()).map(str::to_owned)
                .unwrap_or_else(|| format!("# {}\n你是平级协作成员，没有固定指挥体；按本次工具与任务板协商工作。职责：{}\n", member.name, member.description));
            anyhow::ensure!(prompt.len() <= 128 * 1024, "成员提示词过大");
            member.prompt_file = format!("{}/PROMPT.md", member.identifier);
            std::fs::create_dir(staging.join(&member.identifier))?;
            durable_file(staging.join(&member.prompt_file), prompt.as_bytes())?;
            std::fs::File::open(staging.join(&member.identifier))?.sync_all()?;
            durable_file(
                staging
                    .join("agents")
                    .join(format!("{}.json", member.identifier)),
                &serde_json::to_vec_pretty(member)?,
            )?;
        }
        durable_file(
            staging.join("group.json"),
            &serde_json::to_vec_pretty(&meta)?,
        )?;
        std::fs::File::open(staging.join("agents"))?.sync_all()?;
        std::fs::File::open(&staging)?.sync_all()?;
        let mut data = self.load_group(meta.clone(), staging.clone())?;
        let publish = (|| -> anyhow::Result<()> {
            std::fs::rename(&staging, &final_dir)?;
            std::fs::File::open(final_dir.parent().context("缺少组父目录")?)?.sync_all()?;
            std::fs::File::open(&self.dir)?.sync_all()?;
            Ok(())
        })();
        if let Err(error) = publish {
            runs.insert(meta.id.clone(), usize::MAX);
            anyhow::bail!("平级组发布未确认，关闭本组准入；核验目录，不自动重试：{error}");
        }
        data.dir = final_dir;
        groups.insert(meta.id.clone(), data);
        Ok(meta)
    }
}

#[cfg(test)]
#[path = "peer_type_tests.rs"]
mod type_tests;
