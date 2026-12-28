//! Windows 的普通文件句柄不能打开目录做 fsync。先刷写完整临时文件，再用同目录的
//! 写穿重命名发布定义。技能归档、版本与学习登记使用各自的现有提交协议。
use crate::fsdb::windows::move_in_directory;
use crate::registry::skills::check_skill_file_target;
use anyhow::{Context, Result};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
};

pub(super) fn replace_definition_file(path: &Path, content: &str) -> Result<()> {
    check_skill_file_target(path)?;
    let parent = path.parent().context("登记目录不存在")?.canonicalize()?;
    let target = parent.join(path.file_name().context("登记文件名无效")?);
    let temporary = parent.join(format!(".agent-{}.tmp", crate::types::new_id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| -> Result<()> {
        let mut file = file;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        check_skill_file_target(path)?;
        move_in_directory(&temporary, &target, true)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

/// 旧平铺定义也能被 reload 发现。先将其移出 .json 命名空间再清理，避免删除后
/// 目录同步报错导致新文件已存在但内存仍引用旧登记。
pub(super) fn retire_definition(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => anyhow::ensure!(meta.is_file(), "登记目标不是常规文件"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let parent = path.parent().context("登记目录不存在")?.canonicalize()?;
    let target = parent.join(path.file_name().context("登记文件名无效")?);
    let retired = parent.join(format!(".retired-agent-{}.tmp", crate::types::new_id()));
    move_in_directory(&target, &retired, false)?;
    fs::remove_file(retired)?;
    Ok(())
}
