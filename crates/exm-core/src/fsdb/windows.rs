//! Windows 普通文件句柄无法同步目录。首次创建使用同目录写穿重命名，
//! 已有日志只追加并刷写文件，不替换其他写者已经发布的内容。
use anyhow::{Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    MoveFileExW, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_WRITE_THROUGH, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH,
};

pub(crate) fn move_in_directory(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
        if value.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "文件路径含 NUL",
            ));
        }
        value.push(0);
        Ok(value)
    }
    let (from, to) = (wide(from)?, wide(to)?);
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    // SAFETY: 两个路径均为以 NUL 结尾的 UTF-16，缓冲区在同步调用期间保持有效。
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .append(true)
        .custom_flags(FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OPEN_REPARSE_POINT);
    super::open_bounded_log(options, path)
}

fn write_and_sync(mut file: File, line: &[u8]) -> io::Result<()> {
    file.write_all(line)?;
    file.sync_all()
}

pub(super) fn append_durable(path: &Path, line: &[u8]) -> Result<()> {
    match open_append(path) {
        Ok(file) => return Ok(write_and_sync(file, line)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = path.parent().context("缺少日志目录")?.canonicalize()?;
    let target = parent.join(path.file_name().context("缺少日志文件名")?);
    let temporary = parent.join(format!(".log-{}.tmp", crate::types::new_id()));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)?;
    let result = write_and_sync(file, line).and_then(|()| {
        match move_in_directory(&temporary, &target, false) {
            // 只有目标已由其他写者先行创建时，本次记录才确定尚未发布。
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                fs::remove_file(&temporary)?;
                write_and_sync(open_append(&target)?, line)
            }
            result => result,
        }
    });
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result.map_err(Into::into)
}
