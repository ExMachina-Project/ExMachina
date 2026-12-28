//! 入站暂存不是来源登记或读取/外发授权；登记仍须匹配完整原用户消息。
use super::{MediaError, MAX_MEDIA_BYTES};
use std::path::{Path, PathBuf};

/// 仅供可信通道适配器保存已接收字节。拒绝路径重定向、特殊文件和内容不符的旧缓存；
/// 不覆盖已有文件、不复制到其他项目，也不把文件存在当作原会话的材料授权。
pub fn persist_inbound_media(
    root: &Path,
    channel: &str,
    name: &str,
    bytes: &[u8],
) -> Result<PathBuf, MediaError> {
    persist_at(root, channel, None, name, bytes)
}

/// 真实通道保存使用原会话子目录；同项目的另一会话不能把该文件重新当成此次入站。
pub fn persist_bound_inbound_media(
    root: &Path,
    channel: &str,
    session: &str,
    name: &str,
    bytes: &[u8],
) -> Result<PathBuf, MediaError> {
    persist_at(root, channel, Some(session), name, bytes)
}

fn persist_at(
    root: &Path,
    channel: &str,
    session: Option<&str>,
    name: &str,
    bytes: &[u8],
) -> Result<PathBuf, MediaError> {
    let invalid = || {
        MediaError::new(
            "invalid_media",
            "入站暂存边界、内容或受控文件检查失败；未生成预览引用",
        )
    };
    let component = |value: &str| {
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    if bytes.is_empty()
        || bytes.len() as u64 > MAX_MEDIA_BYTES
        || !component(channel)
        || session.is_some_and(|session| !component(session))
    {
        return Err(invalid());
    }
    #[cfg(not(unix))]
    {
        let _ = (root, name);
        Err(MediaError::new(
            "unsupported",
            "当前平台缺少已验证的描述符相对入站暂存后端",
        ))
    }
    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            fs::{File, OpenOptions},
            io::{Read, Write},
            os::{
                fd::{AsRawFd, FromRawFd},
                unix::fs::{MetadataExt, OpenOptionsExt},
            },
        };
        let result = (|| -> std::io::Result<PathBuf> {
            let root = root.canonicalize()?;
            let mut directory = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&root)?;
            for component in [".exmachina", "inbox", channel].into_iter().chain(session) {
                let name = CString::new(component)
                    .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
                // SAFETY：每次成功的描述符只转交一个File；父句柄和C字符串覆盖系统调用。
                let made = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) };
                if made != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                } else {
                    directory.sync_all()?;
                }
                let fd = unsafe {
                    libc::openat(
                        directory.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                directory = unsafe { File::from_raw_fd(fd) };
            }
            let extension = name
                .rsplit('.')
                .next()
                .filter(|extension| {
                    !extension.is_empty()
                        && extension.len() <= 5
                        && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
                .unwrap_or("bin")
                .to_ascii_lowercase();
            let filename = format!("{}.{extension}", &super::digest(bytes)[..16]);
            let filename_c = CString::new(filename.as_str())
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            let fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    filename_c.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_NONBLOCK
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd >= 0 {
                let mut file = unsafe { File::from_raw_fd(fd) };
                file.write_all(bytes)?;
                file.sync_all()?;
                directory.sync_all()?;
            } else {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
                let fd = unsafe {
                    libc::openat(
                        directory.as_raw_fd(),
                        filename_c.as_ptr(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let file = unsafe { File::from_raw_fd(fd) };
                let metadata = file.metadata()?;
                if !metadata.is_file()
                    || metadata.nlink() != 1
                    || metadata.len() != bytes.len() as u64
                {
                    return Err(std::io::ErrorKind::InvalidData.into());
                }
                let mut previous = Vec::new();
                file.take(MAX_MEDIA_BYTES + 1).read_to_end(&mut previous)?;
                // 截断指纹仅作去重键；实际完整字节必须相同，不能因缓存命中跳过校验。
                if previous.as_slice() != bytes {
                    return Err(std::io::ErrorKind::InvalidData.into());
                }
            }
            let path = root.join(".exmachina/inbox").join(channel);
            Ok(session
                .map_or_else(|| path.clone(), |session| path.join(session))
                .join(filename))
        })();
        result.map_err(|_| invalid())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn 入站暂存拒绝目录重定向_缓存篡改_链接和超界通道且不覆盖证据() {
        use std::os::unix::fs::symlink;
        let root = PathBuf::from("/tmp/opencode")
            .join(format!("inbound-storage-{}", crate::types::new_id()));
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, workspace.join(".exmachina")).unwrap();
        assert!(persist_inbound_media(&workspace, "channel", "file.txt", b"safe").is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_file(workspace.join(".exmachina")).unwrap();
        let path = persist_inbound_media(&workspace, "channel", "file.txt", b"safe").unwrap();
        assert_eq!(
            persist_inbound_media(&workspace, "channel", "renamed.txt", b"safe").unwrap(),
            path
        );
        std::fs::write(&path, b"evil").unwrap();
        assert!(persist_inbound_media(&workspace, "channel", "file.txt", b"safe").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"evil");
        std::fs::remove_file(&path).unwrap();
        let victim = outside.join("victim");
        std::fs::write(&victim, b"safe").unwrap();
        symlink(&victim, &path).unwrap();
        assert!(persist_inbound_media(&workspace, "channel", "file.txt", b"safe").is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&victim, &path).unwrap();
        assert!(persist_inbound_media(&workspace, "channel", "file.txt", b"safe").is_err());
        for channel in ["", "..", "../outside", "/outside", "channel/other"] {
            assert!(persist_inbound_media(&workspace, channel, "file.txt", b"safe").is_err());
        }
        assert_eq!(std::fs::read(victim).unwrap(), b"safe");
        std::fs::remove_dir_all(root).unwrap();
    }
}
