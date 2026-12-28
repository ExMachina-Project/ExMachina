//! 只使用隔离目录与故障屏障，不以静态源码或可读文件证明提交已经耐久。
#![cfg(unix)]

use super::*;
use crate::registry::LocalRegistry;
use crate::types::{LearningSourceScope, SkillDef, SkillVisibility};

fn fixture() -> (LocalRegistry, PathBuf) {
    let root =
        PathBuf::from("/tmp/opencode").join(format!("skill-commit-{}", crate::types::new_id()));
    (LocalRegistry::new(root.join("entities")).unwrap(), root)
}

fn skill(id: &str, instructions: &str) -> SkillDef {
    SkillDef {
        id: id.into(),
        name: "隔离技能提交".into(),
        instructions: instructions.into(),
        triggers: vec!["提交核验".into()],
        ..Default::default()
    }
}

fn unconfirmed<T: std::fmt::Debug>(result: Result<T>) {
    let error = result.unwrap_err();
    assert!(
        error.downcast_ref::<SkillCommitUnconfirmed>().is_some(),
        "{error:#}"
    );
    assert!(error.to_string().starts_with("skill_commit_unconfirmed"));
}

fn closed(registry: &LocalRegistry, definition: &SkillDef) {
    unconfirmed(registry.load_skills());
    unconfirmed(registry.load_skills_readonly());
    unconfirmed(registry.load_skills_readonly_diagnostics());
    unconfirmed(registry.skill_history_snapshot(&definition.id));
    unconfirmed(registry.skill_is_deleted(&definition.id));
    unconfirmed(registry.list_deleted_skills());
    unconfirmed(registry.export_skill_md(&definition.id));
    unconfirmed(registry.write_skill_versioned(definition));
    unconfirmed(registry.write_skill(definition));
    unconfirmed(registry.update_skill_content(
        &definition.id,
        &crate::types::SkillContentUpdate {
            expected_version: definition.version,
            name: definition.name.clone(),
            instructions: definition.instructions.clone(),
            description: None,
            triggers: None,
            agents: None,
            required_tools: None,
            dependencies: None,
        },
    ));
    unconfirmed(registry.import_skill_md(&crate::registry::render_skill_md(definition)));
    unconfirmed(registry.remove_skill_versioned(&definition.id));
    unconfirmed(registry.remove_skill(&definition.id));
    unconfirmed(registry.rollback_skill(&definition.id, 1));
}

#[test]
fn 正文发布后失败保留实际版本并关闭读写_新句柄和别名不能清闩() {
    for operation in ["create", "update", "restore"] {
        let (registry, root) = fixture();
        let mut next = skill("publish-boundary", "候选新正文。");
        if operation != "create" {
            let current = registry
                .write_skill_versioned(&skill(&next.id, "原正文。"))
                .unwrap();
            next = SkillDef {
                instructions: next.instructions.clone(),
                ..current
            };
            if operation == "restore" {
                registry.remove_skill_versioned(&next.id).unwrap();
            }
        }
        coordination(&root)
            .unwrap()
            .fail_at(SkillCommitBarrier::AfterPublish);
        unconfirmed(registry.write_skill_versioned(&next));
        let slot = root.join("entities/skills").join(&next.id);
        let published = std::fs::read(slot.join("SKILL.md")).unwrap();
        let raw = String::from_utf8(published.clone()).unwrap();
        assert!(raw.contains("候选新正文。"));
        assert!(raw.contains(if operation == "create" {
            "version: 1\n"
        } else {
            "version: 2\n"
        }));
        if operation != "create" {
            assert!(std::fs::read_to_string(slot.join(".history/v1.md"))
                .unwrap()
                .contains("原正文。"));
        }
        if operation == "restore" {
            assert!(
                slot.join(".deleted").is_file(),
                "清理尚未确认，证据不能丢弃"
            );
        }
        closed(&registry, &next);
        let reopened = LocalRegistry::new(root.join("entities/.")).unwrap();
        closed(&reopened, &next);
        let usage = root.join("entities/skills/.usage.jsonl");
        let previous_usage = std::fs::read(&usage).ok();
        reopened.record_skill_use(&next.id, true);
        assert_eq!(
            std::fs::read(&usage).ok(),
            previous_usage,
            "统计不能旁路关闭状态继续写"
        );
        assert_eq!(std::fs::read(slot.join("SKILL.md")).unwrap(), published);
        let (independent, _) = fixture();
        assert!(independent
            .write_skill_versioned(&skill("independent", "另一根仍可用。"))
            .is_ok());
    }
}

#[test]
fn 归档已写后的错误不继续替换正文_保留归档并关闩() {
    let (registry, root) = fixture();
    let current = registry
        .write_skill_versioned(&skill("archive-boundary", "确切原正文。"))
        .unwrap();
    let live = root.join("entities/skills/archive-boundary/SKILL.md");
    let before = std::fs::read(&live).unwrap();
    let next = SkillDef {
        instructions: "不得继续发布的正文。".into(),
        ..current.clone()
    };
    coordination(&root)
        .unwrap()
        .fail_at(SkillCommitBarrier::AfterArchive);
    unconfirmed(registry.write_skill_versioned(&next));
    assert_eq!(std::fs::read(&live).unwrap(), before);
    assert_eq!(
        std::fs::read_to_string(root.join("entities/skills/archive-boundary/.history/v1.md"))
            .unwrap(),
        crate::registry::render_skill_md(&current)
    );
    closed(&registry, &next);
}

#[test]
fn 删除标记或正文移除后失败均保留证据_不重新注入旧JSON() {
    for barrier in [
        SkillCommitBarrier::AfterMarker,
        SkillCommitBarrier::AfterLiveRemoval,
    ] {
        let (registry, root) = fixture();
        let current = registry
            .write_skill_versioned(&skill("delete-boundary", "保留删除证据。"))
            .unwrap();
        let directory = root.join("entities/skills");
        let slot = directory.join(&current.id);
        let legacy = directory.join(format!("{}.json", current.id));
        std::fs::write(&legacy, serde_json::to_vec(&current).unwrap()).unwrap();
        coordination(&root).unwrap().fail_at(barrier);
        unconfirmed(registry.remove_skill_versioned(&current.id));
        assert!(slot.join(".deleted").is_file());
        assert!(slot.join(".history/v1.md").is_file());
        assert_eq!(
            slot.join("SKILL.md").is_file(),
            barrier == SkillCommitBarrier::AfterMarker
        );
        assert_eq!(legacy.is_file(), barrier == SkillCommitBarrier::AfterMarker);
        closed(&registry, &current);
        closed(
            &LocalRegistry::new(root.join("entities")).unwrap(),
            &current,
        );
    }
}

fn legacy_fixture(registry: &LocalRegistry, root: &Path) -> (SkillDef, Vec<u8>) {
    let mut old = skill("legacy-private", "旧版冻结正文。");
    old.source = "learning".into();
    old.created_at = "original-created".into();
    old.visibility = Some(SkillVisibility::Scoped(LearningSourceScope {
        version: 1,
        source_session: "original-source".into(),
        source_created_at: "original-time".into(),
        source_generation: None,
        domain: "a".repeat(64),
        session_only: true,
        agent: None,
    }));
    let bytes = serde_json::to_vec(&old).unwrap();
    let directory = root.join("entities/skills");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("legacy-private.json"), &bytes).unwrap();
    assert_eq!(registry.load_skills_readonly().unwrap()[0].version, 0);
    assert!(!directory.join(&old.id).exists(), "读取不迁移旧JSON");
    (old, bytes)
}

#[test]
fn 旧JSON基线或最终正文暂存后核权拒绝不丢原定义_不会留下空槽遮挡旧源() {
    for reject_at in ["baseline", "content"] {
        let (registry, root) = fixture();
        let (old, bytes) = legacy_fixture(&registry, &root);
        let directory = root.join("entities/skills");
        let next = SkillDef {
            instructions: "未经授权的新正文。".into(),
            ..old.clone()
        };
        let rejected = std::cell::Cell::new(false);
        let error = registry
            .write_skill_versioned_checked(&next, &|| {
                let staged = if reject_at == "baseline" {
                    std::fs::read_dir(&directory)?
                        .filter_map(|entry| entry.ok())
                        .any(|entry| {
                            entry
                                .file_name()
                                .to_string_lossy()
                                .starts_with(".skill-slot-")
                        })
                } else {
                    std::fs::read_dir(directory.join(&old.id)).is_ok_and(|entries| {
                        entries
                            .filter_map(|entry| entry.ok())
                            .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                    })
                };
                if staged {
                    rejected.set(true);
                    anyhow::bail!("最终来源授权已撤回");
                }
                Ok(())
            })
            .unwrap_err();
        assert!(rejected.get(), "故障须命中指定暂存窗口");
        assert!(
            error.downcast_ref::<SkillCommitUnconfirmed>().is_none(),
            "尚未发布新正文的明确拒绝不能冒称提交未知"
        );
        assert_eq!(
            std::fs::read(directory.join("legacy-private.json")).unwrap(),
            bytes
        );
        let available = registry.load_skills_readonly().unwrap().pop().unwrap();
        assert_eq!(available.version, old.version);
        assert_eq!(available.instructions, old.instructions);
        assert_eq!(available.visibility, old.visibility);
        assert_eq!(available.created_at, old.created_at);
        if reject_at == "baseline" {
            assert!(!directory.join(&old.id).exists());
        }
        let written = registry.write_skill_versioned(&next).unwrap();
        assert_eq!(written.version, 1);
        assert_eq!(written.visibility, old.visibility);
        assert!(!directory.join("legacy-private.json").exists());
        let history = registry.skill_history_detailed(&old.id).unwrap();
        assert_eq!(
            history.iter().map(|row| row.version).collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(history[0].instructions, old.instructions);
        assert_eq!(history[0].visibility, old.visibility);
    }
}

#[test]
fn 旧JSON基线发布未确认关闭原生入口_不删除旧档或按新槽猜测成功() {
    let (registry, root) = fixture();
    let (old, bytes) = legacy_fixture(&registry, &root);
    coordination(&root)
        .unwrap()
        .fail_at(SkillCommitBarrier::AfterLegacyBaseline);
    unconfirmed(registry.write_skill_versioned(&old));
    assert_eq!(
        std::fs::read(root.join("entities/skills/legacy-private.json")).unwrap(),
        bytes
    );
    assert!(root
        .join("entities/skills/legacy-private/SKILL.md")
        .is_file());
    closed(&registry, &old);
}

#[test]
fn 旧目录已移动但同步未确认时不回退或伪报空清单() {
    let (registry, root) = fixture();
    let current = skill("directory-move", "目录迁移证据。");
    let old = root.join("skills");
    std::fs::create_dir_all(old.join(&current.id)).unwrap();
    std::fs::write(
        old.join(&current.id).join("SKILL.md"),
        crate::registry::render_skill_md(&current),
    )
    .unwrap();
    coordination(&root)
        .unwrap()
        .fail_at(SkillCommitBarrier::AfterDirectoryMove);
    unconfirmed(registry.load_skills());
    assert!(!old.exists());
    assert!(root
        .join("entities/skills/directory-move/SKILL.md")
        .is_file());
    closed(&registry, &current);
}

#[test]
fn 首次创建最终核权拒绝回收本次空槽_后续显式写入无需修复() {
    let (registry, root) = fixture();
    let next = skill("empty-slot", "明确核权后才能发布。");
    let slot = root.join("entities/skills/empty-slot");
    let rejected = std::cell::Cell::new(false);
    let error = registry
        .write_skill_versioned_checked(&next, &|| {
            if std::fs::read_dir(&slot).is_ok_and(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            }) {
                rejected.set(true);
                anyhow::bail!("写前明确拒绝");
            }
            Ok(())
        })
        .unwrap_err();
    assert!(rejected.get());
    assert!(error.downcast_ref::<SkillCommitUnconfirmed>().is_none());
    assert!(!slot.exists());
    assert!(registry.load_skills_readonly().unwrap().is_empty());
    assert_eq!(registry.write_skill_versioned(&next).unwrap().version, 1);
}

#[test]
fn 重开时正文与删除标记冲突只留诊断_不回退旧JSON或自动修复() {
    let (registry, root) = fixture();
    let current = registry
        .write_skill_versioned(&skill("ambiguous-state", "不能猜测生效的正文。"))
        .unwrap();
    let directory = root.join("entities/skills");
    std::fs::write(
        directory.join("ambiguous-state/.deleted"),
        "deletion-not-confirmed",
    )
    .unwrap();
    std::fs::write(
        directory.join("ambiguous-state.json"),
        serde_json::to_vec(&current).unwrap(),
    )
    .unwrap();
    let reopened = LocalRegistry::new(root.join("entities")).unwrap();
    let (visible, diagnostics) = reopened.load_skills_readonly_diagnostics().unwrap();
    assert!(visible.is_empty());
    assert!(!diagnostics.is_empty());
    assert!(reopened.skill_history_snapshot(&current.id).is_err());
    assert!(reopened.write_skill_versioned(&current).is_err());
    assert!(reopened.remove_skill_versioned(&current.id).is_err());
    assert!(directory.join("ambiguous-state/SKILL.md").is_file());
    assert!(directory.join("ambiguous-state/.deleted").is_file());
}

#[test]
fn 技能正文超过单文件读取上限时先拒绝归档_不删除唯一当前版() {
    let (registry, root) = fixture();
    let directory = root.join("entities/skills/expanded-archive");
    std::fs::create_dir_all(&directory).unwrap();
    let raw = format!(
        "---\nid: expanded-archive\nname: expanded\nversion: 1\n---\n{}\n",
        "正文".repeat(300_000)
    );
    assert!(raw.len() > super::super::skills::MAX_SKILL_FILE_BYTES);
    let path = directory.join("SKILL.md");
    std::fs::write(&path, &raw).unwrap();
    let error = registry
        .remove_skill_versioned("expanded-archive")
        .unwrap_err();
    assert!(
        error.downcast_ref::<SkillCommitUnconfirmed>().is_none(),
        "完整读取前拒绝，不误关闩"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    assert!(!directory.join(".deleted").exists());
    assert!(!directory.join(".history/v1.md").exists());
    assert!(
        registry.load_skills_readonly().unwrap().is_empty(),
        "超限技能不能在读面继续注入"
    );
    assert!(registry
        .write_skill_versioned(&skill("expanded-archive", "不得覆盖超限原文。"))
        .is_err());
}

#[test]
fn 原技能可完整读取但归档转义膨胀超限时提前拒绝_不删原文或创建历史() {
    let (registry, root) = fixture();
    let directory = root.join("entities/skills/rendered-archive");
    std::fs::create_dir_all(&directory).unwrap();
    let raw = format!("---\nid: rendered-archive\nname: expanded\nversion: 1\ndescription: '{}'\n---\n保留原始正文。\n", "\"".repeat(300_000));
    assert!(raw.len() < super::super::skills::MAX_SKILL_FILE_BYTES);
    let path = directory.join("SKILL.md");
    std::fs::write(&path, &raw).unwrap();
    let parsed = registry.load_skills_readonly().unwrap().pop().unwrap();
    assert_eq!(parsed.description.len(), 300_000);
    assert!(
        crate::registry::render_skill_md(&parsed).len()
            > super::super::skills::MAX_SKILL_FILE_BYTES,
        "必须覆盖渲染膨胀，不能以原文件读取超限代替"
    );
    let error = registry.remove_skill_versioned(&parsed.id).unwrap_err();
    assert!(error.downcast_ref::<SkillCommitUnconfirmed>().is_none());
    let error = registry
        .write_skill_versioned(&skill(&parsed.id, "不得先归档再覆盖。"))
        .unwrap_err();
    assert!(error.downcast_ref::<SkillCommitUnconfirmed>().is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    assert!(!directory.join(".deleted").exists());
    assert!(!directory.join(".history").exists());
    assert_eq!(registry.load_skills_readonly().unwrap().len(), 1);
    registry
        .write_skill_versioned(&skill(
            "healthy-after-render-rejection",
            "已知拒绝不关闩其他技能。",
        ))
        .unwrap();
}

#[test]
fn 标准槽为普通文件也不能复活同id旧JSON_读写判定一致() {
    let (registry, root) = fixture();
    let old = skill("occupied-slot", "不能重新暴露的旧全局正文。");
    let directory = root.join("entities/skills");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("occupied-slot.json"),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    std::fs::write(directory.join("occupied-slot"), "not-a-directory").unwrap();
    let valid = registry
        .write_skill_versioned(&skill("healthy", "其他技能仍可用。"))
        .unwrap();
    let (loaded, diagnostics) = registry.load_skills_readonly_diagnostics().unwrap();
    assert_eq!(
        loaded
            .iter()
            .map(|skill| skill.id.as_str())
            .collect::<Vec<_>>(),
        vec![valid.id.as_str()]
    );
    assert_eq!(diagnostics.len(), 1);
    assert!(!diagnostics[0].contains(&old.instructions));
    assert!(registry.export_skill_md(&old.id).unwrap().is_none());
    assert!(registry.write_skill_versioned(&old).is_err());
    assert!(registry.remove_skill_versioned(&old.id).is_err());
    assert!(registry.list_deleted_skills().is_err());
    assert_eq!(
        std::fs::read_to_string(directory.join("occupied-slot")).unwrap(),
        "not-a-directory"
    );
}

#[test]
fn 历史缺口跨范围或删除证明缺失在读面与续写前共同拒绝_不关闩其他技能() {
    for fault in [
        "first",
        "middle",
        "tail",
        "all",
        "scope",
        "marker-empty",
        "marker-missing",
    ] {
        let (registry, root) = fixture();
        let mut current = registry
            .write_skill_versioned(&skill("complete-chain", "第一版。"))
            .unwrap();
        for body in ["第二版。", "第三版。", "第四版。"] {
            current.instructions = body.into();
            current = registry.write_skill_versioned(&current).unwrap();
        }
        registry
            .write_skill_versioned(&skill("healthy", "不受其他技能坏历史影响。"))
            .unwrap();
        let slot = root.join("entities/skills/complete-chain");
        let history = slot.join(".history");
        let live_before = std::fs::read(slot.join("SKILL.md")).unwrap();
        match fault {
            "first" => {
                std::fs::remove_file(history.join("v1.md")).unwrap();
            }
            "middle" => {
                std::fs::remove_file(history.join("v2.md")).unwrap();
            }
            "tail" => {
                std::fs::remove_file(history.join("v3.md")).unwrap();
            }
            "all" => {
                for version in 1..=3 {
                    std::fs::remove_file(history.join(format!("v{version}.md"))).unwrap();
                }
            }
            "scope" => {
                let mut private = skill("complete-chain", "第二版。");
                private.version = 2;
                private.source = "learning".into();
                private.visibility = Some(SkillVisibility::Scoped(LearningSourceScope {
                    version: 1,
                    source_session: "another-private-source".into(),
                    source_created_at: "another-time".into(),
                    source_generation: None,
                    domain: "f".repeat(64),
                    session_only: true,
                    agent: None,
                }));
                std::fs::write(
                    history.join("v2.md"),
                    crate::registry::render_skill_md(&private),
                )
                .unwrap();
            }
            _ => {
                registry.remove_skill_versioned(&current.id).unwrap();
                if fault == "marker-empty" {
                    std::fs::write(slot.join(".deleted"), " \n").unwrap();
                } else {
                    std::fs::remove_file(slot.join(".deleted")).unwrap();
                }
            }
        }
        let (loaded, diagnostics) = registry.load_skills_readonly_diagnostics().unwrap();
        assert_eq!(
            loaded
                .iter()
                .map(|skill| skill.id.as_str())
                .collect::<Vec<_>>(),
            vec!["healthy"],
            "{fault}"
        );
        assert_eq!(diagnostics.len(), 1, "{fault}");
        assert!(
            registry.export_skill_md(&current.id).unwrap().is_none(),
            "{fault}: 导出不能旁路完整链"
        );
        assert!(
            registry.skill_history_snapshot(&current.id).is_err(),
            "{fault}"
        );
        assert!(registry.rollback_skill(&current.id, 1).is_err(), "{fault}");
        let error = registry.write_skill_versioned(&current).unwrap_err();
        assert!(
            error.downcast_ref::<SkillCommitUnconfirmed>().is_none(),
            "{fault}: 旧链拒绝不是新提交未知"
        );
        assert!(
            registry.remove_skill_versioned(&current.id).is_err(),
            "{fault}"
        );
        if !fault.starts_with("marker-") {
            assert_eq!(std::fs::read(slot.join("SKILL.md")).unwrap(), live_before);
        }
        assert!(
            registry
                .write_skill_versioned(&skill("healthy", "另一条链仍可显式更新。"))
                .is_ok(),
            "{fault}"
        );
    }
}

#[test]
fn 已删除历史缺口不作为可恢复清单或幂等删除成功_原证据保留() {
    let (registry, root) = fixture();
    let first = registry
        .write_skill_versioned(&skill("deleted-chain", "原正文。"))
        .unwrap();
    registry.write_skill_versioned(&first).unwrap();
    registry.remove_skill_versioned(&first.id).unwrap();
    let slot = root.join("entities/skills/deleted-chain");
    std::fs::remove_file(slot.join(".history/v1.md")).unwrap();
    let history_before = std::fs::read(slot.join(".history/v2.md")).unwrap();
    assert!(registry.list_deleted_skills().is_err());
    assert!(registry.skill_history_snapshot(&first.id).is_err());
    assert!(
        registry.remove_skill_versioned(&first.id).is_err(),
        "坏删除证据不能返回已删除幂等成功"
    );
    assert!(registry.write_skill_versioned(&first).is_err());
    assert!(slot.join(".deleted").is_file());
    assert!(!slot.join("SKILL.md").exists());
    assert_eq!(
        std::fs::read(slot.join(".history/v2.md")).unwrap(),
        history_before
    );
}

#[test]
fn 清理旧载体已知不合法先拒绝_不先归档发布再报未知() {
    for fault in ["directory", "symlink"] {
        let (registry, root) = fixture();
        let current = registry
            .write_skill_versioned(&skill("cleanup-preflight", "原正文保持不变。"))
            .unwrap();
        let directory = root.join("entities/skills");
        let slot = directory.join(&current.id);
        let before = std::fs::read(slot.join("SKILL.md")).unwrap();
        let blocker = directory.join("cleanup-preflight.json");
        if fault == "directory" {
            std::fs::create_dir(&blocker).unwrap();
        } else {
            std::os::unix::fs::symlink(root.join("outside-must-not-be-touched"), &blocker).unwrap();
        }
        let next = SkillDef {
            instructions: "不得先发布的新正文。".into(),
            ..current.clone()
        };
        for error in [
            registry.write_skill_versioned(&next).unwrap_err(),
            registry.remove_skill_versioned(&current.id).unwrap_err(),
        ] {
            assert!(
                error.downcast_ref::<SkillCommitUnconfirmed>().is_none(),
                "{fault}: {error:#}"
            );
        }
        assert_eq!(std::fs::read(slot.join("SKILL.md")).unwrap(), before);
        assert!(!slot.join(".history/v1.md").exists());
        assert!(!slot.join(".deleted").exists());
        assert!(!root.join("outside-must-not-be-touched").exists());
        if fault == "directory" {
            std::fs::remove_dir(&blocker).unwrap();
        } else {
            std::fs::remove_file(&blocker).unwrap();
        }
        assert_eq!(
            registry.write_skill_versioned(&next).unwrap().version,
            2,
            "明确拒绝不关闭同根准入"
        );
    }
}

#[test]
fn 清理目标在最终检查时变化导致晚期失败必须报告未知_不能吞成成功() {
    let (registry, root) = fixture();
    let current = registry
        .write_skill_versioned(&skill("late-cleanup", "原正文。"))
        .unwrap();
    let slot = root.join("entities/skills/late-cleanup");
    let legacy = root.join("entities/skills/late-cleanup.json");
    let changed = std::cell::Cell::new(false);
    let next = SkillDef {
        instructions: "已发布但清理待核验的正文。".into(),
        ..current
    };
    let result = registry.write_skill_versioned_checked(&next, &|| {
        let staged = std::fs::read_dir(&slot)?
            .filter_map(|entry| entry.ok())
            .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"));
        if staged && !changed.replace(true) {
            std::fs::create_dir(&legacy)?;
        }
        Ok(())
    });
    assert!(changed.get());
    unconfirmed(result);
    let published = std::fs::read_to_string(slot.join("SKILL.md")).unwrap();
    assert!(published.contains(&next.instructions) && published.contains("version: 2\n"));
    assert!(slot.join(".history/v1.md").is_file() && legacy.is_dir());
    closed(&registry, &next);
    assert_eq!(
        std::fs::read_to_string(slot.join("SKILL.md")).unwrap(),
        published
    );
}

#[test]
fn 缺冻结范围的旧学习技能不能靠显式global补票_删除后也保持未知范围() {
    let (registry, root) = fixture();
    let mut old = skill("unknown-learning", "不得补范围的旧经验。");
    old.source = "learning".into();
    let first = registry.write_skill_versioned(&old).unwrap();
    let mut upgrade = first.clone();
    upgrade.visibility = Some(SkillVisibility::Global);
    let slot = root.join("entities/skills/unknown-learning");
    let before = std::fs::read(slot.join("SKILL.md")).unwrap();
    assert!(registry.write_skill_versioned(&upgrade).is_err());
    assert_eq!(std::fs::read(slot.join("SKILL.md")).unwrap(), before);
    assert!(!slot.join(".history/v1.md").exists());
    registry.remove_skill_versioned(&first.id).unwrap();
    assert!(registry.write_skill_versioned(&upgrade).is_err());
    assert_eq!(registry.write_skill_versioned(&old).unwrap().version, 2);
    assert!(
        registry.load_skills_readonly().unwrap()[0]
            .visibility
            .is_none(),
        "恢复不补发冻结范围"
    );
}
