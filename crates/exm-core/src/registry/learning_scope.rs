//! 学习个体登记代际：定义相同不代表被删除后重建的是同一次登记。
//! 只在宿主候选提交时耐久接纳；读面不建目录、不补票。不是模型或执行授权。

use super::*;
use serde::{Deserialize, Serialize};

const MAX_REGISTRATIONS: usize = 1024;
const MAX_INDEX_BYTES: usize = 512 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Registration {
    group: String,
    group_created_at: Option<String>,
    identifier: String,
    generation: String,
    active: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Index {
    version: u32,
    registrations: Vec<Registration>,
}

#[derive(Clone, Copy)]
enum Access {
    Read,
    Admit,
    Retire,
}

#[derive(Default)]
struct Coordination {
    closed: bool,
    /// 已观测的耐久证据只能由本协调器续写；同进程回退文件不能恢复旧代际。
    digest: Option<String>,
}

impl LocalRegistry {
    /// 同根的多个注册表句柄也共享登记替换/学习快照临界区；不提供跨进程排他。
    pub(super) fn learning_mutation_lock(
        &self,
    ) -> anyhow::Result<std::sync::Arc<parking_lot::Mutex<()>>> {
        type Locks = std::collections::HashMap<PathBuf, std::sync::Arc<parking_lot::Mutex<()>>>;
        static ROOTS: std::sync::OnceLock<parking_lot::Mutex<Locks>> = std::sync::OnceLock::new();
        Ok(ROOTS
            .get_or_init(Default::default)
            .lock()
            .entry(self.dir.canonicalize()?)
            .or_default()
            .clone())
    }

    /// 现代组会话冻结了组创建代际；删除并同名重建后，旧学习资产不得继续借旧会话快照可见。
    /// 无组快照的旧会话保持兼容语义，不因升级而被强制要求补发组代际。
    pub(crate) fn check_learning_source_group(
        &self,
        source: &crate::types::Session,
    ) -> anyhow::Result<()> {
        let Some(snapshot) = source.group_snapshot.as_ref() else {
            return Ok(());
        };
        if source.group_id.starts_with("single:") {
            return Ok(());
        }
        let coordination = self.learning_mutation_lock()?;
        let _mutation = coordination.lock();
        let groups = self.groups.read();
        let group = groups
            .get(&source.group_id)
            .context("学习来源组已删除或更名")?;
        anyhow::ensure!(
            snapshot.id == source.group_id
                && snapshot.group_type == source.group_type
                && group.meta.id == snapshot.id
                && group.meta.created_at == snapshot.created_at
                && group.meta.group_type == snapshot.group_type,
            "学习来源组代际或类型已失效；不由同名重建组接管"
        );
        let persisted: GroupMeta = serde_json::from_str(&super::skills::read_skill_file(
            &group.dir.join("group.json"),
        )?)?;
        anyhow::ensure!(
            persisted.id == group.meta.id
                && persisted.created_at == group.meta.created_at
                && persisted.group_type == group.meta.group_type,
            "学习来源组耐久登记与当前缓存不符"
        );
        Ok(())
    }

    /// 读/接纳也先取得同根学习协调锁；登记定义与代际不能在两次独立读之间拼接。
    #[cfg(test)]
    pub(super) fn learning_registration(
        &self,
        group: &str,
        created_at: Option<&str>,
        id: &str,
        admit: bool,
    ) -> anyhow::Result<String> {
        let coordination = self.learning_mutation_lock()?;
        let _mutation = coordination.lock();
        self.learning_registration_locked(group, created_at, id, admit)?
            .context("学习个体缺少当前宿主持久化登记；不按同名身份猜测")
    }

    /// 调用方已经持有同根学习协调锁时使用；不得再次获取 `learning_mutation_lock`。
    pub(super) fn learning_registration_locked(
        &self,
        group: &str,
        created_at: Option<&str>,
        id: &str,
        admit: bool,
    ) -> anyhow::Result<Option<String>> {
        self.learning_registration_access(
            group,
            created_at,
            id,
            if admit { Access::Admit } else { Access::Read },
        )
    }

    /// 先失效学习代际，再删除/替换登记。失败不继续改定义。
    #[cfg(test)]
    pub(super) fn retire_learning_registration(
        &self,
        group: &str,
        created_at: Option<&str>,
        id: &str,
    ) -> anyhow::Result<()> {
        let coordination = self.learning_mutation_lock()?;
        let _mutation = coordination.lock();
        self.retire_learning_registration_locked(group, created_at, id)
    }

    /// 调用方已经持有同根学习协调锁时使用；登记状态锁仍由内部统一取得。
    pub(super) fn retire_learning_registration_locked(
        &self,
        group: &str,
        created_at: Option<&str>,
        id: &str,
    ) -> anyhow::Result<()> {
        self.learning_registration_access(group, created_at, id, Access::Retire)
            .map(|_| ())
    }

    fn learning_registration_access(
        &self,
        group: &str,
        created_at: Option<&str>,
        id: &str,
        access: Access,
    ) -> anyhow::Result<Option<String>> {
        type Locks =
            std::collections::HashMap<PathBuf, std::sync::Arc<parking_lot::Mutex<Coordination>>>;
        static ROOTS: std::sync::OnceLock<parking_lot::Mutex<Locks>> = std::sync::OnceLock::new();
        let root = self.dir.canonicalize()?;
        let coordination = ROOTS
            .get_or_init(Default::default)
            .lock()
            .entry(root.clone())
            .or_default()
            .clone();
        let mut state = coordination.lock();
        anyhow::ensure!(
            !state.closed,
            "learning_registration_unconfirmed：登记代际写入待核验；不补发或重放"
        );
        anyhow::ensure!(
            !group.trim().is_empty() && !id.trim().is_empty(),
            "学习登记引用无效"
        );
        let dir = root.join(".learning-registrations");
        let path = dir.join("index.json");
        let loaded = (|| -> anyhow::Result<Option<Index>> {
            super::skills::check_skill_file_target(&path)?;
            match std::fs::symlink_metadata(&dir) {
                Ok(metadata) => anyhow::ensure!(metadata.is_dir(), "学习登记来源不是常规目录"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    anyhow::ensure!(state.digest.is_none(), "已观测的学习登记目录丢失");
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            }
            // 目录已存在而证据文件丢失/损坏，不能按首次使用重新签发旧身份。
            let index: Index = serde_json::from_str(&super::skills::read_skill_file(&path)?)?;
            anyhow::ensure!(
                index.version == 1 && index.registrations.len() <= MAX_REGISTRATIONS,
                "学习登记版本或完整记录数无效"
            );
            let mut identities = std::collections::BTreeSet::new();
            let mut generations = std::collections::BTreeSet::new();
            for registration in &index.registrations {
                anyhow::ensure!(
                    !registration.group.trim().is_empty()
                        && !registration.identifier.trim().is_empty()
                        && registration
                            .group_created_at
                            .as_deref()
                            .is_none_or(|at| !at.trim().is_empty())
                        && uuid::Uuid::parse_str(&registration.generation).is_ok()
                        && identities.insert((
                            &registration.group,
                            &registration.group_created_at,
                            &registration.identifier
                        ))
                        && generations.insert(&registration.generation),
                    "学习登记证据身份重复、损坏或代际冲突"
                );
            }
            let digest = crate::context_pruning::digest(&index)?;
            anyhow::ensure!(
                state
                    .digest
                    .as_ref()
                    .is_none_or(|expected| expected == &digest),
                "学习登记证据发生宿主外变更或回退；不拼接旧代际"
            );
            Ok(Some(index))
        })();
        let loaded = match loaded {
            Ok(index) => index,
            Err(_) => {
                state.closed = true;
                anyhow::bail!(
                    "learning_registration_unconfirmed：登记证据丢失、损坏或已回退；不补发或重放"
                );
            }
        };
        let existing = loaded.is_some();
        let mut index = if let Some(index) = loaded {
            state.digest = Some(crate::context_pruning::digest(&index)?);
            index
        } else {
            match access {
                Access::Read => anyhow::bail!("学习个体缺少原宿主持久化登记"),
                Access::Retire => return Ok(None), // 从未接纳学习绑定，无旧票据可延续。
                Access::Admit => Index {
                    version: 1,
                    registrations: Vec::new(),
                },
            }
        };
        let position = index.registrations.iter().position(|registration| {
            registration.group == group
                && registration.group_created_at.as_deref() == created_at
                && registration.identifier == id
        });
        match access {
            Access::Read => {
                return Ok(position.and_then(|position| {
                    let registration = &index.registrations[position];
                    registration.active.then(|| registration.generation.clone())
                }))
            }
            Access::Admit => {
                if let Some(position) = position {
                    let registration = &mut index.registrations[position];
                    if registration.active {
                        return Ok(Some(registration.generation.clone()));
                    }
                    registration.generation = crate::types::new_id();
                    registration.active = true;
                } else {
                    anyhow::ensure!(
                        index.registrations.len() < MAX_REGISTRATIONS,
                        "学习登记已满；不删除退役证据或借同名身份复用旧代际"
                    );
                    index.registrations.push(Registration {
                        group: group.into(),
                        group_created_at: created_at.map(str::to_string),
                        identifier: id.into(),
                        generation: crate::types::new_id(),
                        active: true,
                    });
                }
            }
            Access::Retire => {
                let Some(position) = position else {
                    return Ok(None);
                };
                if !index.registrations[position].active {
                    return Ok(None);
                }
                index.registrations[position].active = false;
            }
        }
        let raw = serde_json::to_string(&index)?;
        anyhow::ensure!(
            raw.len() <= MAX_INDEX_BYTES,
            "学习登记超过完整读取上限；不截断旧证据"
        );
        let digest = crate::context_pruning::digest(&index)?;
        let result = (|| -> anyhow::Result<()> {
            if !existing {
                std::fs::create_dir(&dir)?;
                std::fs::File::open(&root)?.sync_all()?;
            }
            super::skills::replace_skill_file(&path, &raw)
        })();
        if result.is_err() {
            state.closed = true;
            anyhow::bail!(
                "learning_registration_unconfirmed：宿主登记代际提交未确认；不继续候选或登记替换"
            );
        }
        state.digest = Some(digest);
        Ok(index
            .registrations
            .into_iter()
            .find(|registration| {
                registration.group == group
                    && registration.group_created_at.as_deref() == created_at
                    && registration.identifier == id
            })
            .filter(|registration| registration.active)
            .map(|registration| registration.generation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(tag: &str) -> LocalRegistry {
        let root = PathBuf::from("/tmp/opencode").join(format!(
            "learning-registration-{tag}-{}",
            crate::types::new_id()
        ));
        LocalRegistry::new(root.join("entities")).unwrap()
    }

    #[test]
    fn 登记读取不补票_退役后同名须新代际_同根句柄共享证据和替换锁() {
        let registry = registry("generation");
        assert!(registry
            .learning_registration("group", Some("created"), "member", false)
            .is_err());
        assert!(!registry.dir.join(".learning-registrations").exists());
        let original = registry
            .learning_registration("group", Some("created"), "member", true)
            .unwrap();
        let second = LocalRegistry::new(registry.dir.join(".")).unwrap();
        assert_eq!(
            second
                .learning_registration("group", Some("created"), "member", false)
                .unwrap(),
            original
        );
        {
            let coordination = registry.learning_mutation_lock().unwrap();
            let _guard = coordination.lock();
            assert!(second
                .learning_mutation_lock()
                .unwrap()
                .try_lock()
                .is_none());
        }
        registry
            .retire_learning_registration("group", Some("created"), "member")
            .unwrap();
        assert!(second
            .learning_registration("group", Some("created"), "member", false)
            .is_err());
        let next = second
            .learning_registration("group", Some("created"), "member", true)
            .unwrap();
        assert_ne!(next, original);
        assert_eq!(
            registry
                .learning_registration("group", Some("created"), "member", false)
                .unwrap(),
            next
        );
    }

    #[test]
    fn 已观测登记丢失损坏或回退后关闭_恢复文件和重建句柄都不清零() {
        for fault in ["missing-file", "missing-directory", "corrupt", "rollback"] {
            let registry = registry(fault);
            registry
                .learning_registration("group", Some("created"), "member", true)
                .unwrap();
            let dir = registry.dir.join(".learning-registrations");
            let path = dir.join("index.json");
            let original = std::fs::read(&path).unwrap();
            registry
                .retire_learning_registration("group", Some("created"), "member")
                .unwrap();
            let latest = std::fs::read(&path).unwrap();
            let moved = registry.dir.join("registration-evidence-retained");
            match fault {
                "missing-file" => std::fs::remove_file(&path).unwrap(),
                "missing-directory" => std::fs::rename(&dir, &moved).unwrap(),
                "corrupt" => std::fs::write(&path, "{truncated").unwrap(),
                "rollback" => std::fs::write(&path, original).unwrap(),
                _ => unreachable!(),
            }
            let error = registry
                .learning_registration("group", Some("created"), "member", true)
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("learning_registration_unconfirmed"),
                "{fault}: {error}"
            );
            if fault == "missing-directory" {
                std::fs::rename(moved, &dir).unwrap();
            }
            std::fs::write(&path, latest).unwrap();
            let reopened = LocalRegistry::new(&registry.dir).unwrap();
            assert!(reopened
                .learning_registration("group", Some("created"), "member", true)
                .is_err());
            assert!(reopened
                .learning_registration("group", Some("created"), "member", false)
                .is_err());
            assert!(reopened
                .retire_learning_registration("group", Some("created"), "member")
                .is_err());
        }
    }
}
