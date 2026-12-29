//! 浏览器自动化 —— `browser` 工具：headless Chrome/Chromium + CDP（Chrome DevTools Protocol）。
//!
//! 设计约束：
//! - **不引第三方驱动**：目标列表走 HTTP（reqwest），CDP 走已有依赖 tokio-tungstenite；
//! - **懒启动常驻**：首次调用拉起浏览器进程，后续调用复用；`close` 或进程退出即回收；
//! - **截图落工作区**：PNG 写到 `.exmachina/screenshots/`，回填相对路径供人查看；
//! - 正文提取在页面内用 JS `innerText` 完成（渲染后的真实文本，比抓 HTML 更干净）。

use crate::config::BrowserConfig;
use anyhow::{bail, Context};
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

#[cfg(windows)]
type BrowserJob = crate::tools::sandbox::WinJob;
#[cfg(not(windows))]
type BrowserJob = ();

/// 自动探测浏览器可执行文件（配置为空时使用）
pub fn find_browser(hint: &str) -> Option<PathBuf> {
    let h = hint.trim();
    if !h.is_empty() {
        let p = PathBuf::from(h);
        return p.is_file().then_some(p);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        let mut push_base = |base: &str, rest: &[&str]| {
            let mut p = PathBuf::from(base);
            for r in rest {
                p.push(r);
            }
            candidates.push(p);
        };
        for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(var) {
                push_base(&base, &["Google", "Chrome", "Application", "chrome.exe"]);
                push_base(&base, &["Microsoft", "Edge", "Application", "msedge.exe"]);
                push_base(&base, &["Chromium", "Application", "chrome.exe"]);
            }
        }
        // Playwright / puppeteer 缓存（本机常用）
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let cache = PathBuf::from(&local).join("ms-playwright");
            if let Ok(entries) = std::fs::read_dir(&cache) {
                let mut dirs: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .map(|n| n.to_string_lossy().starts_with("chromium"))
                            .unwrap_or(false)
                    })
                    .collect();
                dirs.sort();
                for d in dirs.into_iter().rev() {
                    candidates.push(d.join("chrome-win64").join("chrome.exe"));
                    candidates.push(d.join("chrome-win").join("chrome.exe"));
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        for c in [
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/snap/bin/chromium",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ] {
            candidates.push(PathBuf::from(c));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Execution policy supplied by the gateway. Browser automation is still a
/// child process: it must not inherit agent credentials or silently widen the
/// terminal's identity/network boundary.
#[derive(Clone, Debug, Default)]
pub struct BrowserLaunchPolicy {
    /// External HTTP(S) navigation is denied unless the gateway explicitly
    /// enables network access. Loopback fixtures remain available.
    pub allow_network: bool,
    /// Same Linux uid/gid boundary as terminal execution; empty means the
    /// configured execution identity is not enabled.
    pub exec_user: String,
    pub exec_home: String,
}

#[derive(Clone)]
struct BrowserRequestPolicy {
    allow_network: bool,
    workspace_root: PathBuf,
}

impl BrowserRequestPolicy {
    fn allows(&self, raw: &str) -> bool {
        let Ok(url) = reqwest::Url::parse(raw) else {
            return false;
        };
        match url.scheme() {
            "http" | "https" => self.allow_network || browser_url_is_loopback(&url),
            "file" => {
                let Ok(path) = url.to_file_path() else {
                    return false;
                };
                path.canonicalize()
                    .is_ok_and(|path| path.starts_with(&self.workspace_root))
            }
            "about" => raw == "about:blank",
            // In-memory resources do not contact the host or network.
            "data" | "blob" => true,
            _ => false,
        }
    }
}

fn browser_url_is_loopback(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

/// 极简 base64 解码（截图是 data URL 的 base64 段；避免引入新依赖）
fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for &c in s.as_bytes() {
        if c == b'=' {
            break;
        }
        let Some(v) = val(c) else {
            if c.is_ascii_whitespace() {
                continue;
            }
            return None;
        };
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

fn free_port() -> std::io::Result<u16> {
    std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()
        .map(|a| a.port())
}

fn is_navigation_load(
    event: &serde_json::Value,
    session_id: &str,
    frame_id: &str,
    loader_id: &str,
) -> bool {
    event.get("sessionId").and_then(serde_json::Value::as_str) == Some(session_id)
        && event.get("method").and_then(serde_json::Value::as_str) == Some("Page.lifecycleEvent")
        && event
            .pointer("/params/name")
            .and_then(serde_json::Value::as_str)
            == Some("load")
        && event
            .pointer("/params/frameId")
            .and_then(serde_json::Value::as_str)
            == Some(frame_id)
        && event
            .pointer("/params/loaderId")
            .and_then(serde_json::Value::as_str)
            == Some(loader_id)
}

fn count_child_frames(tree: &serde_json::Value) -> usize {
    tree.get("childFrames")
        .and_then(serde_json::Value::as_array)
        .map(|children| {
            children
                .iter()
                .map(|child| 1 + count_child_frames(child))
                .sum()
        })
        .unwrap_or_default()
}

fn validate_locator(
    role: Option<&str>,
    name: Option<&str>,
    text: Option<&str>,
    selector: Option<&str>,
) -> anyhow::Result<()> {
    for (field, value, max_chars) in [
        ("role", role, 64),
        ("name", name, 256),
        ("text", text, 256),
        ("selector", selector, 512),
    ] {
        if let Some(value) = value {
            anyhow::ensure!(!value.trim().is_empty(), "定位字段 {field} 不能是空字符串");
            anyhow::ensure!(
                value.chars().count() <= max_chars,
                "定位字段 {field} 超过 {max_chars} 字符上限"
            );
        }
    }
    Ok(())
}

async fn sleep_until_next_poll(deadline: tokio::time::Instant) -> anyhow::Result<()> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        bail!("条件等待超时");
    }
    tokio::time::sleep(Duration::from_millis(50).min(remaining)).await;
    if tokio::time::Instant::now() >= deadline {
        bail!("条件等待超时");
    }
    Ok(())
}

struct BrowserProfile {
    path: PathBuf,
    temp_path: PathBuf,
    workspace_root: PathBuf,
    owned: bool,
}

impl BrowserProfile {
    fn create(workspace_root: &Path) -> anyhow::Result<Self> {
        let workspace_root = workspace_root
            .canonicalize()
            .context("浏览器工作区必须是已存在的目录")?;
        anyhow::ensure!(workspace_root.is_dir(), "浏览器工作区不是目录");
        let metadata_dir = workspace_root.join(".exmachina");
        ensure_real_directory(&metadata_dir)?;
        let parent = metadata_dir.join("browser");
        ensure_real_directory(&parent)?;
        let temp_root = std::env::temp_dir()
            .canonicalize()
            .context("浏览器临时目录不可解析")?;
        anyhow::ensure!(temp_root.is_dir(), "浏览器临时根不是目录");
        // Each task session receives an opaque ephemeral profile. Exclusive
        // creation prevents adopting or deleting another session's storage.
        for _ in 0..8 {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let path = parent.join(&id);
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    let temp_path = temp_root.join(format!("exm-br-{}", &id[..12]));
                    if let Err(error) = std::fs::create_dir(&temp_path) {
                        let _ = std::fs::remove_dir(&path);
                        return Err(error.into());
                    }
                    return Ok(Self {
                        path,
                        temp_path,
                        workspace_root: workspace_root.clone(),
                        owned: true,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("无法分配独占浏览器 profile")
    }

    fn remove_owned_dir(path: &Path) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{
                ERROR_DIR_NOT_EMPTY, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
            };
            // Chromium 和系统文件过滤器可能在进程退出后短暂持有句柄。
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut delay = Duration::from_millis(10);
            loop {
                // The normal case for the separate temporary directory is empty. A direct
                // removal skips the enumeration handle required by remove_dir_all on Windows.
                let result = match std::fs::remove_dir(path) {
                    Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                        std::fs::remove_dir_all(path)
                    }
                    result => result,
                };
                match result {
                    Err(error)
                        if matches!(
                            error.raw_os_error().map(|code| code as u32),
                            Some(
                                ERROR_SHARING_VIOLATION
                                    | ERROR_LOCK_VIOLATION
                                    | ERROR_DIR_NOT_EMPTY
                            )
                        ) =>
                    {
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            return Err(error);
                        }
                        std::thread::sleep(delay.min(remaining));
                        delay = (delay * 2).min(Duration::from_millis(100));
                    }
                    result => return result,
                }
            }
        }
        #[cfg(not(windows))]
        std::fs::remove_dir_all(path)
    }

    fn cleanup(&mut self) -> std::io::Result<()> {
        if self.owned {
            let mut first_error = None;
            for path in [&self.path, &self.temp_path] {
                match Self::remove_owned_dir(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) if first_error.is_none() => first_error = Some(error),
                    Err(_) => {}
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            self.owned = false;
        }
        Ok(())
    }

    fn preserve(&mut self) {
        self.owned = false;
    }
}

fn ensure_real_directory(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "浏览器路径组件必须是非符号链接目录：{}",
                path.display()
            );
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::create_dir(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let metadata = std::fs::symlink_metadata(path)?;
                    anyhow::ensure!(
                        metadata.is_dir() && !metadata.file_type().is_symlink(),
                        "浏览器路径组件必须是非符号链接目录：{}",
                        path.display()
                    );
                    Ok(())
                }
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "linux")]
fn set_browser_directory_owner(path: &Path, uid: u32, gid: u32) -> anyhow::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.uid() != uid || metadata.gid() != gid {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        anyhow::ensure!(
            unsafe { libc::chown(path.as_ptr(), uid, gid) } == 0,
            "无法将浏览器目录交给执行身份：{}",
            std::io::Error::last_os_error()
        );
    }
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    anyhow::ensure!(
        unsafe { libc::chmod(path.as_ptr(), 0o700) } == 0,
        "无法收紧浏览器目录权限：{}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn set_browser_directory_owner(_path: &Path, _uid: u32, _gid: u32) -> anyhow::Result<()> {
    Ok(())
}

fn resolve_browser_identity(
    policy: &BrowserLaunchPolicy,
    workspace_root: &Path,
) -> anyhow::Result<Option<crate::config::ExecIdentity>> {
    #[cfg(unix)]
    {
        let identity = crate::config::resolve_exec_identity(&policy.exec_user, &policy.exec_home)
            .map_err(anyhow::Error::msg)?;
        if let Some(identity) = &identity {
            let home = Path::new(&identity.home)
                .canonicalize()
                .with_context(|| format!("浏览器执行身份 HOME 不可用：{}", identity.home))?;
            let workspace = workspace_root.canonicalize()?;
            anyhow::ensure!(
                workspace.starts_with(&home),
                "浏览器工作区越过执行身份边界：workspace={}，execHome={}",
                workspace.display(),
                home.display()
            );
        }
        Ok(identity)
    }
    #[cfg(not(unix))]
    {
        let _ = (policy, workspace_root);
        Ok(None)
    }
}

fn resolve_browser_upload_file(workspace_root: &Path, supplied: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(!supplied.is_empty(), "upload path 不能为空");
    anyhow::ensure!(
        supplied.chars().count() <= 4096,
        "upload path 超过 4096 字符上限"
    );
    let supplied_path = Path::new(supplied);
    anyhow::ensure!(
        !supplied_path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir)),
        "上传路径不得包含 .."
    );
    let root = workspace_root
        .canonicalize()
        .context("浏览器工作区不可用")?;
    let candidate = if supplied_path.is_absolute() {
        supplied_path.to_path_buf()
    } else {
        root.join(supplied_path)
    };
    let canonical = candidate
        .canonicalize()
        .with_context(|| format!("上传文件不存在或无法解析：{}", candidate.display()))?;
    anyhow::ensure!(
        canonical.starts_with(&root),
        "上传路径越界：仅允许当前任务工作区内的文件"
    );
    anyhow::ensure!(
        std::fs::metadata(&canonical)?.is_file(),
        "上传目标必须是普通文件"
    );
    Ok(canonical)
}

fn safe_download_filename(supplied: &str, from_page: bool) -> anyhow::Result<String> {
    anyhow::ensure!(!supplied.is_empty(), "下载文件名不能为空");
    anyhow::ensure!(
        supplied.chars().count() <= 4096,
        "下载文件名超过 4096 字符上限"
    );
    if !from_page {
        anyhow::ensure!(
            !supplied.contains(['/', '\\']) && supplied != "." && supplied != "..",
            "下载文件名不得包含路径组件"
        );
    }
    let basename = if from_page {
        supplied.rsplit(['/', '\\']).next().unwrap_or(supplied)
    } else {
        supplied
    };
    let mut filename = String::new();
    for character in basename.chars() {
        let safe = if character.is_alphanumeric() || matches!(character, '-' | '_' | '.') {
            character
        } else {
            '_'
        };
        if filename.len() + safe.len_utf8() > 180 {
            break;
        }
        filename.push(safe);
    }
    filename = filename.trim_matches(['.', '_']).to_owned();
    if filename.is_empty() || filename == ".." {
        filename = "download.bin".to_owned();
    }
    let stem = Path::new(&filename)
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or(&filename)
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        filename.insert(0, '_');
    }
    Ok(filename)
}

fn safe_download_guid(guid: &str) -> bool {
    !guid.is_empty()
        && guid.len() <= 64
        && guid
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

fn download_filename_with_suffix(filename: &str, suffix: usize) -> String {
    if suffix == 0 {
        return filename.to_owned();
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("download");
    match path.extension().and_then(std::ffi::OsStr::to_str) {
        Some(extension) if !extension.is_empty() => {
            format!("{stem} ({suffix}).{extension}")
        }
        _ => format!("{stem} ({suffix})"),
    }
}

fn remove_download_temp(directory: &Path, guid: &str) {
    if !safe_download_guid(guid) {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let Ok(directory) = open_download_directory(directory) else {
            return;
        };
        for name in [guid.to_owned(), format!("{guid}.crdownload")] {
            if let Ok(name) = std::ffi::CString::new(name) {
                unsafe {
                    libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0);
                }
            }
        }
    }
    #[cfg(not(unix))]
    for name in [guid.to_owned(), format!("{guid}.crdownload")] {
        let path = directory.join(name);
        if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
fn open_download_directory(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let mut directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/")?;
    for component in path.components() {
        let name = match component {
            std::path::Component::RootDir => continue,
            std::path::Component::Normal(name) => std::ffi::CString::new(name.as_bytes())?,
            _ => return Err(std::io::Error::other("下载目录必须为规范化绝对路径")),
        };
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
        directory = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    Ok(directory)
}

fn open_download_source(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        let parent = open_download_directory(
            path.parent()
                .ok_or_else(|| std::io::Error::other("下载文件缺少父目录"))?,
        )?;
        let name = std::ffi::CString::new(
            path.file_name()
                .ok_or_else(|| std::io::Error::other("下载文件缺少文件名"))?
                .as_bytes(),
        )?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }
    #[cfg(not(unix))]
    {
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(std::io::Error::other("下载文件不能是符号链接"));
        }
        std::fs::File::open(path)
    }
}

// Publish only a complete, checked copy, using an exclusive temporary name and
// an atomic no-replace link. On Unix the parent directory stays pinned across
// creation/link/cleanup, so replacing downloads/ with a symlink cannot redirect
// any of those operations outside the captured directory.
struct DownloadPublication {
    file: std::fs::File,
    name: String,
    #[cfg(unix)]
    directory: std::fs::File,
    #[cfg(not(unix))]
    directory: PathBuf,
}

impl DownloadPublication {
    fn create(path: &Path) -> std::io::Result<Self> {
        let name = format!(".download-{}.part", uuid::Uuid::new_v4().simple());
        #[cfg(unix)]
        {
            use std::os::fd::{AsRawFd, FromRawFd};
            let directory = open_download_directory(path)?;
            let encoded = std::ffi::CString::new(name.as_str())?;
            let fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    encoded.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                file: unsafe { std::fs::File::from_raw_fd(fd) },
                name,
                directory,
            })
        }
        #[cfg(not(unix))]
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path.join(&name))?;
            Ok(Self {
                file,
                name,
                directory: path.to_owned(),
            })
        }
    }

    fn publish(&self, filename: &str) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let name = std::ffi::CString::new(self.name.as_str())?;
            let filename = std::ffi::CString::new(filename)?;
            if unsafe {
                libc::linkat(
                    self.directory.as_raw_fd(),
                    name.as_ptr(),
                    self.directory.as_raw_fd(),
                    filename.as_ptr(),
                    0,
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            std::fs::hard_link(
                self.directory.join(&self.name),
                self.directory.join(filename),
            )
        }
    }
}

impl Drop for DownloadPublication {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            if let Ok(name) = std::ffi::CString::new(self.name.as_str()) {
                unsafe {
                    libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), 0);
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::remove_file(self.directory.join(&self.name));
        }
    }
}

impl Drop for BrowserProfile {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

const DIAGNOSTIC_TAIL_BYTES: usize = 16 * 1024;

#[derive(Clone, Default)]
struct DiagnosticTail {
    bytes: Arc<Mutex<VecDeque<u8>>>,
}

impl DiagnosticTail {
    fn push(&self, bytes: &[u8]) {
        let Ok(mut tail) = self.bytes.lock() else {
            return;
        };
        for byte in bytes {
            if tail.len() == DIAGNOSTIC_TAIL_BYTES {
                tail.pop_front();
            }
            tail.push_back(*byte);
        }
    }

    fn text(&self) -> String {
        let Ok(mut tail) = self.bytes.lock() else {
            return String::new();
        };
        String::from_utf8_lossy(tail.make_contiguous())
            .trim()
            .to_owned()
    }
}

fn drain_diagnostics<R: Read + Send + 'static>(
    mut reader: R,
    tail: DiagnosticTail,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => tail.push(&buf[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
            if stop.load(Ordering::Acquire) {
                // One final bounded read is enough for the diagnostic tail;
                // a descendant holding the pipe cannot delay cleanup forever.
                if let Ok(n) = reader.read(&mut buf) {
                    tail.push(&buf[..n]);
                }
                break;
            }
        }
    })
}

#[cfg(unix)]
fn nonblocking_pipe(pipe: &impl std::os::fd::AsRawFd) -> std::io::Result<()> {
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn nonblocking_pipe(_pipe: &impl Read) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn put_in_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(all(not(unix), not(windows)))]
fn put_in_process_group(_cmd: &mut Command) {}

#[cfg(unix)]
fn browser_child_exited(child: &mut Child) -> std::io::Result<bool> {
    let pid = child.id();
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // Keep the group leader unreaped until group termination. Otherwise
        // cleanup could signal an unrelated process after PID reuse.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(unsafe { info.si_pid() } == pid as libc::pid_t);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(not(unix))]
fn browser_child_exited(child: &mut Child) -> std::io::Result<bool> {
    child.try_wait().map(|status| status.is_some())
}

#[cfg(windows)]
fn kill_process_tree(child: &mut Child, job: &mut Option<BrowserJob>) -> std::io::Result<()> {
    // 先发终止请求，再同时核对主进程与作业。作业清空的瞬间主句柄未必已发信号，
    // 清理时也不能只等主进程而遗漏持有 profile 文件的 Chromium 辅助进程。
    let job = job.take();
    if let Some(job) = &job {
        if let Err(error) = job.terminate() {
            let _ = child.kill();
            return Err(error);
        }
    } else {
        child.kill()?;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let exited = child.try_wait()?.is_some();
        let active = job
            .as_ref()
            .map(BrowserJob::active_processes)
            .transpose()?
            .unwrap_or(0);
        if exited && active == 0 {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("浏览器回收超时（主进程已退出={exited}，作业活动进程数={active}）"),
            ));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    }
}

#[cfg(not(windows))]
fn kill_process_tree(child: &mut Child, _job: &mut Option<BrowserJob>) -> std::io::Result<()> {
    #[cfg(unix)]
    let mut group_error = None;
    #[cfg(unix)]
    match browser_child_exited(child) {
        Ok(_) => {
            let pid = child.id() as libc::pid_t;
            // The child is its own process-group leader. Killing the negative
            // pid handles Chromium helpers and shell/script test children too.
            if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    group_error = Some(error);
                }
            }
        }
        Err(error) => group_error = Some(error),
    }
    let _ = child.kill();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "浏览器进程未在收尸期限内退出",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    #[cfg(unix)]
    if let Some(error) = group_error {
        return Err(std::io::Error::other(format!(
            "无法确认整个浏览器进程组已终止: {error}"
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn spawn_browser(cmd: &mut Command) -> std::io::Result<(Child, Option<BrowserJob>)> {
    let (child, job) = crate::tools::sandbox::spawn_browser_in_job(cmd)?;
    Ok((child, Some(job)))
}

#[cfg(not(windows))]
fn spawn_browser(cmd: &mut Command) -> std::io::Result<(Child, Option<BrowserJob>)> {
    put_in_process_group(cmd);
    Ok((cmd.spawn()?, None))
}

struct ChildGuard {
    child: Option<Child>,
    job: Option<BrowserJob>,
    profile: Option<BrowserProfile>,
    diagnostics: DiagnosticTail,
    readers: Vec<JoinHandle<()>>,
    stop_readers: Arc<AtomicBool>,
    cleanup_error: Option<String>,
}

impl ChildGuard {
    fn new(child: Child, job: Option<BrowserJob>, profile: BrowserProfile) -> anyhow::Result<Self> {
        let mut guard = Self {
            child: Some(child),
            job,
            profile: Some(profile),
            diagnostics: DiagnosticTail::default(),
            readers: Vec::new(),
            stop_readers: Arc::new(AtomicBool::new(false)),
            cleanup_error: None,
        };
        if let Some(stdout) = guard.child_mut().stdout.take() {
            nonblocking_pipe(&stdout)?;
            guard.readers.push(drain_diagnostics(
                stdout,
                guard.diagnostics.clone(),
                guard.stop_readers.clone(),
            ));
        }
        if let Some(stderr) = guard.child_mut().stderr.take() {
            nonblocking_pipe(&stderr)?;
            guard.readers.push(drain_diagnostics(
                stderr,
                guard.diagnostics.clone(),
                guard.stop_readers.clone(),
            ));
        }
        Ok(guard)
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("浏览器子进程已移交")
    }

    fn diagnostics(&self) -> String {
        self.diagnostics.text()
    }

    fn cleanup_error(&self) -> Option<&str> {
        self.cleanup_error.as_deref()
    }

    fn cleanup(&mut self) -> String {
        if let Some(mut child) = self.child.take() {
            if let Err(error) = kill_process_tree(&mut child, &mut self.job) {
                self.cleanup_error = Some(error.to_string());
                self.diagnostics
                    .push(format!("\n浏览器进程清理失败: {error}\n").as_bytes());
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        let stop_at = std::time::Instant::now() + Duration::from_millis(250);
        for reader in self.readers.drain(..) {
            while !reader.is_finished() && std::time::Instant::now() < deadline {
                if std::time::Instant::now() >= stop_at {
                    self.stop_readers.store(true, Ordering::Release);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if reader.is_finished() {
                let _ = reader.join();
            } else {
                self.cleanup_error
                    .get_or_insert_with(|| "浏览器诊断管道未在清理期限内关闭".to_owned());
                self.diagnostics
                    .push("\n诊断管道未在清理期限内关闭\n".as_bytes());
            }
        }
        self.stop_readers.store(true, Ordering::Release);
        if let Some(profile) = self.profile.as_mut() {
            if self.cleanup_error.is_some() {
                // A surviving browser may still be using its profile.
                profile.preserve();
            } else if let Err(error) = profile.cleanup() {
                self.cleanup_error = Some(format!("无法清理浏览器 profile: {error}"));
                self.diagnostics
                    .push(format!("\n无法清理浏览器 profile: {error}\n").as_bytes());
            }
        }
        self.diagnostics()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

const MAX_CDP_EVENTS: usize = 256;
const MAX_PENDING_CDP: usize = 256;
const MAX_ELEMENT_REFERENCES: usize = 256;
const MAX_BROWSER_WAIT: Duration = Duration::from_secs(60);
const MAX_BROWSER_FILL_CHARS: usize = 16_384;
const MAX_BROWSER_KEY_LENGTH: usize = 32;
const MAX_BROWSER_SCROLL_DELTA: i64 = 100_000;
const MAX_BROWSER_TABS: usize = 32;
const MAX_BROWSER_DOWNLOADS: usize = 8;
const MAX_BROWSER_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;
const MAX_BROWSER_DOWNLOAD_ARM: Duration = Duration::from_secs(30);
const MAX_BROWSER_DOWNLOAD_TIME: Duration = Duration::from_secs(60);

const INTERACTIVE_ELEMENTS_JS: &str = r#"(() => {
  const nodeStoreKey = Symbol.for('__exmachina_browser_node_store__');
  if (!window[nodeStoreKey]) {
    Object.defineProperty(window, nodeStoreKey, {
      configurable: false,
      enumerable: false,
      value: { nodes: new WeakMap(), next: 1, revision: 0, observer: null }
    });
  }
  const store = window[nodeStoreKey];
  if (!store.observer && document.documentElement && window.MutationObserver) {
    store.observer = new MutationObserver(records => {
      if (records.length) store.revision += 1;
    });
    store.observer.observe(document.documentElement, {
      subtree: true, childList: true, attributes: true, characterData: true
    });
  }
  const nodeKey = e => {
    let key = store.nodes.get(e);
    if (!key) { key = String(store.next++); store.nodes.set(e, key); }
    return key;
  };
  const selectors = 'a[href],button,input:not([type="hidden"]),select,textarea,[role="button"],[role="link"],[role="checkbox"],[role="radio"],[role="switch"],[tabindex]:not([tabindex="-1"])';
  const visible = e => {
    if (!e.isConnected || e.hidden) return false;
    const style = getComputedStyle(e);
    return style.display !== 'none' && style.visibility !== 'hidden' && e.getClientRects().length > 0;
  };
  const role = e => {
    const explicit = e.getAttribute('role');
    if (explicit) return explicit.trim().split(/\s+/)[0];
    const tag = e.tagName.toLowerCase();
    if (tag === 'button') return 'button';
    if (tag === 'a' && e.hasAttribute('href')) return 'link';
    if (tag === 'textarea' || (tag === 'input' && ['text','search','email','url','tel','password','number'].includes(e.type))) return 'textbox';
    if (tag === 'select') return e.multiple ? 'listbox' : 'combobox';
    if (tag === 'input' && e.type === 'checkbox') return 'checkbox';
    if (tag === 'input' && e.type === 'radio') return 'radio';
    if (tag === 'input' && ['button','submit','reset'].includes(e.type)) return 'button';
    if (tag === 'input' && e.type === 'range') return 'slider';
    if (tag === 'input' && e.type === 'file') return 'button';
    if (tag === 'input' && e.type === 'date') return 'textbox';
    return tag;
  };
  const name = e => {
    const aria = e.getAttribute('aria-label');
    if (aria && aria.trim()) return aria.trim();
    const labelledby = e.getAttribute('aria-labelledby');
    if (labelledby) {
      const text = labelledby.split(/\s+/).map(id => document.getElementById(id)?.innerText || document.getElementById(id)?.textContent || '').join(' ').trim();
      if (text) return text;
    }
    if (e.labels && e.labels.length) {
      const text = Array.from(e.labels).map(label => label.innerText || label.textContent || '').join(' ').trim();
      if (text) return text;
    }
    if (e.matches('input[type="button"],input[type="submit"],input[type="reset"]') && e.value) return e.value;
    for (const attr of ['alt','placeholder','title']) {
      const value = e.getAttribute(attr);
      if (value && value.trim()) return value.trim();
    }
    return (e.innerText || e.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 256);
  };
  const selector = e => {
    if (e.id) {
      const idSelector = '#' + CSS.escape(e.id);
      if (document.querySelectorAll(idSelector).length === 1) return idSelector;
    }
    const parts = [];
    let node = e;
    while (node && node.nodeType === Node.ELEMENT_NODE) {
      let part = node.tagName.toLowerCase();
      const parent = node.parentElement;
      if (parent) {
        const peers = Array.from(parent.children).filter(child => child.tagName === node.tagName);
        if (peers.length > 1) part += ':nth-of-type(' + (peers.indexOf(node) + 1) + ')';
      }
      parts.unshift(part);
      if (node === document.documentElement) break;
      node = parent;
    }
    return parts.join(' > ');
  };
  const info = e => ({
    nodeKey: nodeKey(e), pageRevision: store.revision, selector: selector(e),
    tag: e.tagName.toLowerCase(), role: role(e), name: name(e),
    inputType: e.tagName.toLowerCase() === 'input' ? e.type : null,
    clickable: e.matches('a[href],button,input:not([type="hidden"]):not([type="file"]),select,textarea,[role="button"],[role="link"],[role="checkbox"],[role="radio"],[role="switch"],[role="tab"],[role="menuitem"],[tabindex]:not([tabindex="-1"])'),
    text: (e.innerText || e.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 256),
    state: {
      visible: visible(e), enabled: !e.matches(':disabled') && e.getAttribute('aria-disabled') !== 'true',
      checked: ('checked' in e) ? !!e.checked : (e.hasAttribute('aria-checked') ? e.getAttribute('aria-checked') === 'true' : null),
      selected: ('selected' in e) ? !!e.selected : (e.hasAttribute('aria-selected') ? e.getAttribute('aria-selected') === 'true' : null),
      value: ('value' in e) ? String(e.value) : null,
      selectedIndex: (e.tagName.toLowerCase() === 'select') ? e.selectedIndex : null,
      scrollTop: Number(e.scrollTop || 0), scrollLeft: Number(e.scrollLeft || 0),
      scrollHeight: Number(e.scrollHeight || 0), scrollWidth: Number(e.scrollWidth || 0),
      clientHeight: Number(e.clientHeight || 0), clientWidth: Number(e.clientWidth || 0),
      required: !!e.required || e.getAttribute('aria-required') === 'true',
      editable: (e.isContentEditable || ['textarea'].includes(e.tagName.toLowerCase()) || (e.tagName.toLowerCase() === 'input' && !['button','submit','reset','checkbox','radio','file','hidden'].includes(e.type))) && !e.disabled && !e.readOnly
    }
  });
  const interactive = () => Array.from(document.querySelectorAll(selectors)).filter(visible);
  return {
    interactive,
    select: selector => Array.from(document.querySelectorAll(selector)).filter(visible),
    describe: info
  };
})()"#;

#[derive(Clone)]
struct BrowserElementReference {
    tab_id: String,
    frame_id: String,
    loader_id: String,
    navigation_epoch: u64,
    page_revision: u64,
    node_key: String,
    selector: String,
    role: String,
    name: String,
}

#[derive(Clone, Debug)]
struct BrowserTab {
    tab_id: String,
    target_id: String,
    session_id: Option<String>,
    opener_target_id: Option<String>,
    target_type: String,
    url: String,
    title: String,
}

#[derive(Clone, Debug)]
struct BrowserDialog {
    tab_id: String,
    dialog_type: String,
    message: String,
    default_prompt: String,
}

#[derive(Clone, Debug)]
struct BrowserDownload {
    guid: String,
    sequence: u64,
    tab_id: Option<String>,
    suggested_filename: String,
    name_override: Option<String>,
    received_bytes: u64,
    total_bytes: Option<u64>,
    state: String,
    saved_path: Option<String>,
    sha256: Option<String>,
    error: Option<String>,
    deadline: tokio::time::Instant,
    cancel_sent: bool,
    cancel_deadline: Option<tokio::time::Instant>,
}

struct BrowserDownloadArm {
    tab_id: String,
    frame_id: String,
    filename: Option<String>,
    deadline: tokio::time::Instant,
}

#[derive(Default)]
struct BrowserDownloads {
    records: HashMap<String, BrowserDownload>,
    sequence: u64,
    arm: Option<BrowserDownloadArm>,
    request_after_sequence: Option<u64>,
    deny_needed: bool,
    limit_exceeded: bool,
}

impl BrowserDownloads {
    // The CDP reader records these events before the lossy general event queue.
    // Limits therefore remain effective even while no tool call is polling.
    fn capture(&mut self, event: &serde_json::Value) -> bool {
        let method = event.get("method").and_then(serde_json::Value::as_str);
        let params = &event["params"];
        if !matches!(
            method,
            Some("Browser.downloadWillBegin" | "Browser.downloadProgress")
        ) {
            return false;
        }
        let Some(guid) = params["guid"]
            .as_str()
            .filter(|guid| safe_download_guid(guid))
        else {
            return true;
        };
        if method == Some("Browser.downloadWillBegin") {
            if self.records.contains_key(guid) {
                return true;
            }
            if self.records.len() >= MAX_BROWSER_DOWNLOADS {
                let oldest_terminal = self
                    .records
                    .values()
                    .filter(|download| {
                        matches!(download.state.as_str(), "canceled" | "rejected")
                            || download.saved_path.is_some()
                    })
                    .min_by_key(|download| download.sequence)
                    .map(|download| download.guid.clone());
                if let Some(oldest) = oldest_terminal {
                    self.records.remove(&oldest);
                } else {
                    self.limit_exceeded = true;
                    return true;
                }
            }
            let arm = self.arm.take();
            let permitted = arm.as_ref().is_some_and(|arm| {
                tokio::time::Instant::now() < arm.deadline
                    && params["frameId"].as_str() == Some(arm.frame_id.as_str())
            });
            self.sequence = self.sequence.saturating_add(1);
            self.deny_needed = true;
            self.records.insert(
                guid.to_owned(),
                BrowserDownload {
                    guid: guid.to_owned(),
                    sequence: self.sequence,
                    tab_id: arm.as_ref().map(|arm| arm.tab_id.clone()),
                    suggested_filename: params["suggestedFilename"]
                        .as_str()
                        .unwrap_or("download.bin")
                        .chars()
                        .take(4096)
                        .collect(),
                    name_override: arm.and_then(|arm| arm.filename),
                    received_bytes: 0,
                    total_bytes: None,
                    state: "inProgress".to_owned(),
                    saved_path: None,
                    sha256: None,
                    error: (!permitted).then(|| "下载未准备或准备已过期".to_owned()),
                    deadline: tokio::time::Instant::now() + MAX_BROWSER_DOWNLOAD_TIME,
                    cancel_sent: false,
                    cancel_deadline: None,
                },
            );
        } else if let Some(download) = self.records.get_mut(guid) {
            if download.state != "inProgress" {
                return true;
            }
            let number = |key: &str| {
                params[key]
                    .as_f64()
                    .filter(|value| value.is_finite() && *value >= 0.0)
                    .map(|value| value as u64)
            };
            download.received_bytes = number("receivedBytes").unwrap_or(download.received_bytes);
            download.total_bytes = number("totalBytes")
                .filter(|bytes| *bytes > 0)
                .or(download.total_bytes);
            if download.received_bytes > MAX_BROWSER_DOWNLOAD_BYTES
                || download
                    .total_bytes
                    .is_some_and(|bytes| bytes > MAX_BROWSER_DOWNLOAD_BYTES)
            {
                download.error = Some(format!("下载超过 {MAX_BROWSER_DOWNLOAD_BYTES} 字节上限"));
            }
            if let Some(state @ ("inProgress" | "completed" | "canceled")) =
                params["state"].as_str()
            {
                download.state = if state != "inProgress" && download.error.is_some() {
                    "rejected"
                } else {
                    state
                }
                .to_owned();
            }
        }
        true
    }
}

#[derive(Clone, Debug)]
struct BrowserKeySpec {
    key: String,
    code: String,
    virtual_key_code: i64,
    text: Option<String>,
}

fn browser_key_spec(input: &str) -> anyhow::Result<BrowserKeySpec> {
    let key = input.trim();
    anyhow::ensure!(!key.is_empty(), "key 不能为空");
    anyhow::ensure!(
        key.chars().count() <= MAX_BROWSER_KEY_LENGTH,
        "key 长度超过 {MAX_BROWSER_KEY_LENGTH} 字符上限"
    );
    let named = match key {
        "Enter" => Some(("Enter", "Enter", 13, None)),
        "Tab" => Some(("Tab", "Tab", 9, None)),
        "Escape" | "Esc" => Some(("Escape", "Escape", 27, None)),
        "Backspace" => Some(("Backspace", "Backspace", 8, None)),
        "Delete" => Some(("Delete", "Delete", 46, None)),
        "Home" => Some(("Home", "Home", 36, None)),
        "End" => Some(("End", "End", 35, None)),
        "PageUp" => Some(("PageUp", "PageUp", 33, None)),
        "PageDown" => Some(("PageDown", "PageDown", 34, None)),
        "ArrowUp" => Some(("ArrowUp", "ArrowUp", 38, None)),
        "ArrowDown" => Some(("ArrowDown", "ArrowDown", 40, None)),
        "ArrowLeft" => Some(("ArrowLeft", "ArrowLeft", 37, None)),
        "ArrowRight" => Some(("ArrowRight", "ArrowRight", 39, None)),
        "Insert" => Some(("Insert", "Insert", 45, None)),
        "Space" | " " => Some((" ", "Space", 32, Some(" "))),
        "F1" => Some(("F1", "F1", 112, None)),
        "F2" => Some(("F2", "F2", 113, None)),
        "F3" => Some(("F3", "F3", 114, None)),
        "F4" => Some(("F4", "F4", 115, None)),
        "F5" => Some(("F5", "F5", 116, None)),
        "F6" => Some(("F6", "F6", 117, None)),
        "F7" => Some(("F7", "F7", 118, None)),
        "F8" => Some(("F8", "F8", 119, None)),
        "F9" => Some(("F9", "F9", 120, None)),
        "F10" => Some(("F10", "F10", 121, None)),
        "F11" => Some(("F11", "F11", 122, None)),
        "F12" => Some(("F12", "F12", 123, None)),
        _ => None,
    };
    if let Some((key, code, virtual_key_code, text)) = named {
        return Ok(BrowserKeySpec {
            key: key.to_owned(),
            code: code.to_owned(),
            virtual_key_code,
            text: text.map(str::to_owned),
        });
    }
    let mut chars = key.chars();
    let character = chars.next().context("key 不能为空")?;
    anyhow::ensure!(chars.next().is_none(), "不支持的 key：{key}");
    if character.is_ascii_alphabetic() {
        let upper = character.to_ascii_uppercase();
        return Ok(BrowserKeySpec {
            key: character.to_string(),
            code: format!("Key{upper}"),
            virtual_key_code: upper as i64,
            text: Some(character.to_string()),
        });
    }
    if character.is_ascii_digit() {
        return Ok(BrowserKeySpec {
            key: character.to_string(),
            code: format!("Digit{character}"),
            virtual_key_code: character as i64,
            text: Some(character.to_string()),
        });
    }
    bail!("不支持的 key：{key}")
}

fn browser_modifier_specs(modifiers: &str) -> anyhow::Result<(Vec<BrowserKeySpec>, i64)> {
    let mut specs = Vec::new();
    let mut mask = 0;
    for modifier in modifiers
        .split(['+', ',', ' '])
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let (key, code, virtual_key_code, bit) = match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ("Control", "ControlLeft", 17, 2),
            "shift" => ("Shift", "ShiftLeft", 16, 8),
            "alt" => ("Alt", "AltLeft", 18, 1),
            "meta" | "cmd" | "command" => ("Meta", "MetaLeft", 91, 4),
            other => bail!("不支持的修饰键：{other}"),
        };
        anyhow::ensure!(mask & bit == 0, "修饰键重复：{modifier}");
        mask |= bit;
        specs.push(BrowserKeySpec {
            key: key.to_owned(),
            code: code.to_owned(),
            virtual_key_code,
            text: None,
        });
    }
    Ok((specs, mask))
}
type CdpSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type CdpWriter = SplitSink<CdpSocket, Message>;
type CdpReader = SplitStream<CdpSocket>;
type PendingCdp = Arc<
    parking_lot::Mutex<
        HashMap<u64, tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>>,
    >,
>;

/// Reader 任务持有通道和状态副本，但只弱引用 dispatcher，避免生命周期成环。
struct CdpReaderState {
    dispatcher: std::sync::Weak<CdpDispatcher>,
    pending: PendingCdp,
    events: tokio::sync::mpsc::Sender<serde_json::Value>,
    disconnected: tokio::sync::watch::Sender<Option<String>>,
    event_overflow: Arc<AtomicUsize>,
    stop_reader: tokio::sync::watch::Receiver<bool>,
    stop_signal: tokio::sync::watch::Sender<bool>,
    downloads: Arc<parking_lot::Mutex<BrowserDownloads>>,
}

struct PendingCdpGuard {
    pending: PendingCdp,
    id: u64,
}

impl Drop for PendingCdpGuard {
    fn drop(&mut self) {
        self.pending.lock().remove(&self.id);
    }
}

/// Owns the CDP socket and routes every response to its request waiter while
/// retaining asynchronous browser events in a bounded queue.
struct CdpDispatcher {
    writer: tokio::sync::Mutex<CdpWriter>,
    pending: PendingCdp,
    events: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<serde_json::Value>>,
    disconnected: tokio::sync::watch::Sender<Option<String>>,
    stop_reader: tokio::sync::watch::Sender<bool>,
    next_id: AtomicU64,
    event_overflow: Arc<AtomicUsize>,
    downloads: Arc<parking_lot::Mutex<BrowserDownloads>>,
    download_control: tokio::sync::Mutex<()>,
    request_policy: BrowserRequestPolicy,
}

fn increment_event_overflow(counter: &AtomicUsize) {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_add(1);
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

impl CdpDispatcher {
    fn new(
        socket: CdpSocket,
        download_dir: PathBuf,
        request_policy: BrowserRequestPolicy,
    ) -> Arc<Self> {
        let (writer, reader) = socket.split();
        let (event_tx, events) = tokio::sync::mpsc::channel(MAX_CDP_EVENTS);
        let (disconnected, _) = tokio::sync::watch::channel(None);
        let (stop_reader, stop_rx) = tokio::sync::watch::channel(false);
        let pending = Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let event_overflow = Arc::new(AtomicUsize::new(0));
        let downloads = Arc::new(parking_lot::Mutex::new(BrowserDownloads::default()));
        let dispatcher = Arc::new(Self {
            writer: tokio::sync::Mutex::new(writer),
            pending: pending.clone(),
            events: tokio::sync::Mutex::new(events),
            disconnected: disconnected.clone(),
            stop_reader: stop_reader.clone(),
            next_id: AtomicU64::new(1),
            event_overflow: event_overflow.clone(),
            downloads: downloads.clone(),
            download_control: tokio::sync::Mutex::new(()),
            request_policy,
        });
        tokio::spawn(Self::read_loop(
            reader,
            CdpReaderState {
                dispatcher: Arc::downgrade(&dispatcher),
                pending,
                events: event_tx,
                disconnected,
                event_overflow,
                stop_reader: stop_rx,
                stop_signal: stop_reader,
                downloads,
            },
        ));
        tokio::spawn(Self::watch_downloads(
            Arc::downgrade(&dispatcher),
            download_dir,
        ));
        dispatcher
    }

    async fn read_loop(mut reader: CdpReader, state: CdpReaderState) {
        let CdpReaderState {
            dispatcher,
            pending,
            events,
            disconnected,
            event_overflow,
            mut stop_reader,
            stop_signal,
            downloads,
        } = state;
        let reason = loop {
            let message = tokio::select! {
                biased;
                changed = stop_reader.changed() => {
                    if changed.is_err() || *stop_reader.borrow() {
                        break "CDP reader 已关闭".to_owned();
                    }
                    continue;
                }
                message = reader.next() => message,
            };
            match message {
                Some(Ok(Message::Text(text))) => {
                    let Ok(message) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    if let Some(id) = message.get("id").and_then(serde_json::Value::as_u64) {
                        if let Some(waiter) = pending.lock().remove(&id) {
                            let result = if let Some(reason) = disconnected.borrow().clone() {
                                Err(reason)
                            } else if let Some(error) = message.get("error") {
                                Err(format!("CDP 错误：{error}"))
                            } else {
                                Ok(message
                                    .get("result")
                                    .cloned()
                                    .unwrap_or(serde_json::Value::Null))
                            };
                            let _ = waiter.send(result);
                        }
                    } else if downloads.lock().capture(&message) {
                        continue;
                    } else if message.get("method").and_then(serde_json::Value::as_str)
                        == Some("Target.attachedToTarget")
                    {
                        if let Some(dispatcher) = dispatcher.upgrade() {
                            tokio::spawn(async move {
                                dispatcher.configure_auto_attached_target(message).await;
                            });
                        }
                        continue;
                    } else if message.get("method").and_then(serde_json::Value::as_str)
                        == Some("Fetch.requestPaused")
                    {
                        if let Some(dispatcher) = dispatcher.upgrade() {
                            tokio::spawn(async move {
                                dispatcher.resolve_paused_request(message).await;
                            });
                        }
                        continue;
                    } else if let Err(tokio::sync::mpsc::error::TrySendError::Full(_)) =
                        events.try_send(message)
                    {
                        increment_event_overflow(&event_overflow);
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    break format!("CDP 连接已关闭：{frame:?}");
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => break format!("CDP 读取失败：{error}"),
                None => break "CDP 连接已断开".to_owned(),
            }
        };
        Self::fail_pending(&pending, &disconnected, &stop_signal, reason);
    }

    async fn resolve_paused_request(&self, event: serde_json::Value) {
        let Some(session_id) = event.get("sessionId").and_then(serde_json::Value::as_str) else {
            return;
        };
        let Some(request_id) = event
            .pointer("/params/requestId")
            .and_then(serde_json::Value::as_str)
        else {
            return;
        };
        let url = event
            .pointer("/params/request/url")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let (method, params) = if self.request_policy.allows(url) {
            (
                "Fetch.continueRequest",
                serde_json::json!({ "requestId": request_id }),
            )
        } else {
            (
                "Fetch.failRequest",
                serde_json::json!({ "requestId": request_id, "errorReason": "BlockedByClient" }),
            )
        };
        if let Err(error) = self
            .command(method, params, Some(session_id), Duration::from_secs(2))
            .await
        {
            Self::fail_pending(
                &self.pending,
                &self.disconnected,
                &self.stop_reader,
                format!("浏览器请求策略无法维持，已关闭 CDP 会话：{error}"),
            );
        }
    }

    async fn configure_auto_attached_target(self: Arc<Self>, event: serde_json::Value) {
        let result = async {
            let params = event
                .get("params")
                .context("Target.attachedToTarget 缺少 params")?;
            let session_id = params
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .context("Target.attachedToTarget 缺少 sessionId")?;
            let waiting_for_debugger = params
                .get("waitingForDebugger")
                .and_then(serde_json::Value::as_bool)
                .context("Target.attachedToTarget 缺少 waitingForDebugger")?;
            let target_type = params
                .pointer("/targetInfo/type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            anyhow::ensure!(
                matches!(
                    target_type,
                    "page" | "iframe" | "worker" | "service_worker" | "shared_worker"
                ),
                "不支持为目标类型 {target_type} 安装浏览器请求策略"
            );
            self.command(
                "Fetch.enable",
                serde_json::json!({
                    "patterns": [{ "urlPattern": "*", "requestStage": "Request" }],
                }),
                Some(session_id),
                Duration::from_secs(2),
            )
            .await?;
            if waiting_for_debugger {
                self.command(
                    "Runtime.runIfWaitingForDebugger",
                    serde_json::json!({}),
                    Some(session_id),
                    Duration::from_secs(2),
                )
                .await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            Self::fail_pending(
                &self.pending,
                &self.disconnected,
                &self.stop_reader,
                format!("浏览器附加目标请求策略失败，已关闭 CDP 会话：{error}"),
            );
        }
    }

    fn fail_pending(
        pending: &PendingCdp,
        disconnected: &tokio::sync::watch::Sender<Option<String>>,
        stop_reader: &tokio::sync::watch::Sender<bool>,
        reason: String,
    ) {
        disconnected.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(reason.clone());
                true
            } else {
                false
            }
        });
        stop_reader.send_replace(true);
        let waiters = std::mem::take(&mut *pending.lock());
        for (_, waiter) in waiters {
            let _ = waiter.send(Err(reason.clone()));
        }
    }

    async fn watch_downloads(dispatcher: std::sync::Weak<Self>, download_dir: PathBuf) {
        loop {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let Some(cdp) = dispatcher.upgrade() else {
                break;
            };
            let _control = cdp.download_control.lock().await;
            if cdp.disconnected.borrow().is_some() {
                let mut downloads = cdp.downloads.lock();
                downloads.arm = None;
                for download in downloads.records.values_mut() {
                    if download.state == "inProgress" {
                        download.state = "failed".to_owned();
                        download.error = Some("CDP 连接已断开，下载未确认完成".to_owned());
                    }
                }
                break;
            }
            let (deny, cancel, failed) = {
                let mut downloads = cdp.downloads.lock();
                if downloads
                    .arm
                    .as_ref()
                    .is_some_and(|arm| tokio::time::Instant::now() >= arm.deadline)
                {
                    downloads.arm = None;
                    downloads.deny_needed = true;
                }
                let mut cancel = Vec::new();
                let mut cancellation_stalled = false;
                for download in downloads.records.values_mut() {
                    if download.state != "inProgress" {
                        if matches!(download.state.as_str(), "canceled" | "rejected") {
                            remove_download_temp(&download_dir, &download.guid);
                        }
                        continue;
                    }
                    let partial = download_dir.join(format!("{}.crdownload", download.guid));
                    if std::fs::symlink_metadata(partial)
                        .is_ok_and(|metadata| metadata.len() > MAX_BROWSER_DOWNLOAD_BYTES)
                    {
                        download.error =
                            Some(format!("下载超过 {MAX_BROWSER_DOWNLOAD_BYTES} 字节上限"));
                    }
                    if tokio::time::Instant::now() >= download.deadline {
                        download.error = Some("下载超过总时长上限".to_owned());
                    }
                    if download.error.is_some() && !download.cancel_sent {
                        download.cancel_sent = true;
                        download.cancel_deadline =
                            Some(tokio::time::Instant::now() + Duration::from_secs(3));
                        cancel.push(download.guid.clone());
                    }
                    cancellation_stalled |= download
                        .cancel_deadline
                        .is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
                }
                (
                    std::mem::take(&mut downloads.deny_needed),
                    cancel,
                    downloads.limit_exceeded || cancellation_stalled,
                )
            };
            let result = async {
                anyhow::ensure!(!failed, "下载超过资源上限或取消未在期限内确认");
                if deny {
                    cdp.command(
                        "Browser.setDownloadBehavior",
                        serde_json::json!({
                            "behavior": "deny", "eventsEnabled": true,
                        }),
                        None,
                        Duration::from_secs(2),
                    )
                    .await?;
                }
                for guid in cancel {
                    let result = cdp
                        .command(
                            "Browser.cancelDownload",
                            serde_json::json!({ "guid": guid }),
                            None,
                            Duration::from_secs(2),
                        )
                        .await;
                    if let Err(error) = result {
                        let terminal = cdp
                            .downloads
                            .lock()
                            .records
                            .get(&guid)
                            .is_some_and(|download| download.state != "inProgress");
                        if !terminal {
                            return Err(error);
                        }
                    }
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(error) = result {
                // Losing the safety control is not permission to continue
                // downloading indefinitely. Shut down this browser, not peers.
                let _ = cdp
                    .command(
                        "Browser.close",
                        serde_json::json!({}),
                        None,
                        Duration::from_secs(1),
                    )
                    .await;
                cdp.close();
                let mut downloads = cdp.downloads.lock();
                downloads.arm = None;
                for download in downloads
                    .records
                    .values_mut()
                    .filter(|download| download.state == "inProgress")
                {
                    download.state = "failed".to_owned();
                    download.error = Some(format!("下载安全控制失败：{error}"));
                }
                break;
            }
        }
    }

    async fn command(
        &self,
        method: &str,
        params: serde_json::Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> anyhow::Result<serde_json::Value> {
        if let Some(reason) = self.disconnected.borrow().clone() {
            bail!("{reason}");
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut payload = serde_json::json!({ "id": id, "method": method, "params": params });
        if let Some(session_id) = session_id {
            if !method.starts_with("Target.") {
                payload["sessionId"] = serde_json::json!(session_id);
            }
        }
        let (waiter, response) = tokio::sync::oneshot::channel();
        {
            // Pair the disconnected check with insertion. The reader publishes
            // disconnection before draining this same map, so no waiter can
            // be inserted after the final drain and then hang until timeout.
            let mut pending = self.pending.lock();
            if let Some(reason) = self.disconnected.borrow().clone() {
                bail!("{reason}");
            }
            if pending.len() >= MAX_PENDING_CDP {
                bail!("CDP 待决请求已达到上限（{MAX_PENDING_CDP}）");
            }
            pending.insert(id, waiter);
        }
        let _pending_guard = PendingCdpGuard {
            pending: self.pending.clone(),
            id,
        };
        let send = async {
            self.writer
                .lock()
                .await
                .send(Message::Text(payload.to_string()))
                .await
        };
        match tokio::time::timeout_at(deadline, send).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let reason = format!("CDP 发送失败：{error}");
                Self::fail_pending(
                    &self.pending,
                    &self.disconnected,
                    &self.stop_reader,
                    reason.clone(),
                );
                bail!("{reason}");
            }
            Err(_) => {
                let reason = format!("CDP 命令发送超时（{method}）");
                Self::fail_pending(
                    &self.pending,
                    &self.disconnected,
                    &self.stop_reader,
                    reason.clone(),
                );
                bail!("{reason}");
            }
        }
        match tokio::time::timeout_at(deadline, response).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(error))) => bail!("{error}"),
            Ok(Err(_)) => bail!("CDP 响应分发器已停止"),
            Err(_) => {
                bail!("CDP 命令超时（{method}，{}s）", timeout.as_secs());
            }
        }
    }

    async fn next_event(&self) -> Option<serde_json::Value> {
        self.events.lock().await.recv().await
    }

    async fn try_next_event(&self) -> Option<serde_json::Value> {
        self.events.lock().await.try_recv().ok()
    }

    fn close(&self) {
        self.disconnected
            .send_replace(Some("CDP 会话已关闭".to_owned()));
        self.stop_reader.send_replace(true);
        let waiters = std::mem::take(&mut *self.pending.lock());
        for (_, waiter) in waiters {
            let _ = waiter.send(Err("CDP 会话已关闭".to_owned()));
        }
    }

    fn dropped_events(&self) -> usize {
        self.event_overflow.load(Ordering::Relaxed)
    }
}

/// 浏览器会话：进程 + 浏览器级 CDP 连接（页面会话经 Target.attachToTarget 展平）
pub struct BrowserSession {
    process: ChildGuard,
    cdp: Arc<CdpDispatcher>,
    timeout_secs: u64,
    /// 页面会话 id（flatten 模式：所有页面命令都带它）
    session_id: Option<String>,
    /// 当前选中的会话内标签页；对外只暴露不透明 tabId，不暴露 CDP target/session id。
    active_tab_id: Option<String>,
    tabs: HashMap<String, BrowserTab>,
    pending_dialogs: HashMap<String, BrowserDialog>,
    download_dir: PathBuf,
    workspace_download_dir: PathBuf,
    downloads: Arc<parking_lot::Mutex<BrowserDownloads>>,
    allow_network: bool,
    deferred_events: tokio::sync::Mutex<VecDeque<serde_json::Value>>,
    element_references: HashMap<String, BrowserElementReference>,
    navigation_epoch: u64,
}

impl BrowserSession {
    pub(crate) fn is_disconnected(&self) -> bool {
        self.cdp.disconnected.borrow().is_some()
    }

    pub fn belongs_to(&self, workspace_root: &Path) -> bool {
        let canonical = workspace_root.canonicalize().ok();
        self.process
            .profile
            .as_ref()
            .is_some_and(|profile| Some(&profile.workspace_root) == canonical.as_ref())
    }

    fn validate_navigation_url(&self, raw: &str) -> anyhow::Result<()> {
        let url = reqwest::Url::parse(raw).context("浏览器 URL 无效")?;
        match url.scheme() {
            "http" | "https" => {
                anyhow::ensure!(
                    self.allow_network || browser_url_is_loopback(&url),
                    "浏览器联网策略拒绝外部地址；请显式开启 sandbox.allowNetwork"
                );
            }
            "file" => {
                anyhow::ensure!(
                    url.host_str().is_none() || url.host_str() == Some("localhost"),
                    "file:// 仅允许本地工作区路径"
                );
                let path = url
                    .to_file_path()
                    .map_err(|_| anyhow::anyhow!("file:// 路径无法解析"))?;
                let canonical = path
                    .canonicalize()
                    .with_context(|| format!("file:// 目标不存在：{}", path.display()))?;
                let workspace = self
                    .process
                    .profile
                    .as_ref()
                    .context("浏览器工作区归属已丢失")?
                    .workspace_root
                    .clone();
                anyhow::ensure!(
                    canonical.starts_with(&workspace),
                    "file:// 仅允许当前任务工作区内的文件"
                );
            }
            "about" => anyhow::ensure!(raw == "about:blank", "about:// 仅允许 about:blank"),
            other => bail!("浏览器不支持该 URL 协议：{other}"),
        }
        Ok(())
    }

    /// 拉起浏览器并连上第一个页面目标。直接调用采用最小安全策略；网关调用
    /// 使用 `launch_with_policy` 注入任务的联网和执行身份边界。
    pub async fn launch(cfg: &BrowserConfig, workspace_root: &Path) -> anyhow::Result<Self> {
        Self::launch_with_policy(cfg, workspace_root, &BrowserLaunchPolicy::default()).await
    }

    pub async fn launch_with_policy(
        cfg: &BrowserConfig,
        workspace_root: &Path,
        policy: &BrowserLaunchPolicy,
    ) -> anyhow::Result<Self> {
        let exe = find_browser(&cfg.executable).context(
            "未找到 Chrome/Chromium/Edge 可执行文件：请在「设置 → 浏览器自动化」填写 browser.executable",
        )?;
        let identity = resolve_browser_identity(policy, workspace_root)?;
        let startup_timeout = cfg.timeout_secs.clamp(1, 60);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(startup_timeout);
        let port = free_port().context("无法分配 loopback CDP 端口")?;
        let profile = BrowserProfile::create(workspace_root)?;
        let user_data_dir = profile.path.clone();
        let download_dir = profile.path.join("downloads");
        std::fs::create_dir(&download_dir).context("创建浏览器隔离下载目录失败")?;
        let workspace_download_dir = profile.workspace_root.join("downloads");
        if let Some(identity) = &identity {
            set_browser_directory_owner(&profile.path, identity.uid, identity.gid)?;
            set_browser_directory_owner(&download_dir, identity.uid, identity.gid)?;
        }
        let browser_home = identity
            .as_ref()
            .map(|identity| PathBuf::from(&identity.home))
            .unwrap_or_else(|| profile.workspace_root.join(".exmachina/browser-home"));
        let browser_tmp = profile.temp_path.clone();
        if identity.is_none() {
            ensure_real_directory(&browser_home)?;
        }
        ensure_real_directory(&browser_tmp)?;
        if let Some(identity) = &identity {
            set_browser_directory_owner(&browser_tmp, identity.uid, identity.gid)?;
        }
        let mut cmd = Command::new(&exe);
        if cfg.headless {
            cmd.arg("--headless=new");
        }
        match cfg.sandbox.trim().to_ascii_lowercase().as_str() {
            "required" => {
                #[cfg(target_os = "linux")]
                if identity.as_ref().is_some_and(|identity| identity.uid == 0)
                    || (identity.is_none() && unsafe { libc::geteuid() } == 0)
                {
                    bail!(
                        "浏览器沙箱要求在非 root 身份下运行；如工作台已提供其他隔离，请显式选择 browser.sandbox=unsafe-no-sandbox"
                    );
                }
            }
            "unsafe-no-sandbox" => {
                cmd.arg("--no-sandbox");
            }
            other => bail!("不支持的浏览器沙箱策略：{other}（支持 required / unsafe-no-sandbox）"),
        }
        if !policy.allow_network {
            cmd.args([
                "--disable-background-networking",
                "--disable-sync",
                "--disable-component-update",
                "--host-resolver-rules=MAP * ~NOTFOUND,EXCLUDE localhost,EXCLUDE 127.0.0.1,EXCLUDE ::1",
                "--proxy-server=http://127.0.0.1:9",
                "--proxy-bypass-list=localhost;127.*;[::1]",
            ]);
        }
        cmd.args([
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-extensions",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--hide-scrollbars",
            "--remote-debugging-address=127.0.0.1",
            &format!("--remote-debugging-port={port}"),
            &format!("--user-data-dir={}", user_data_dir.display()),
            "about:blank",
        ])
        .env_clear()
        .current_dir(&profile.workspace_root)
        .env("HOME", &browser_home)
        .env("TMPDIR", &browser_tmp)
        .env("TMP", &browser_tmp)
        .env("TEMP", &browser_tmp);
        for key in crate::tools::sandbox::ENV_ALLOW {
            if !matches!(*key, "HOME" | "USER" | "CARGO_HOME" | "RUSTUP_HOME") {
                if let Ok(value) = std::env::var(key) {
                    cmd.env(key, value);
                }
            }
        }
        if let Some(identity) = &identity {
            cmd.env("USER", &policy.exec_user);
            cmd.env("CARGO_HOME", Path::new(&identity.home).join(".cargo"));
            cmd.env("RUSTUP_HOME", Path::new(&identity.home).join(".rustup"));
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::process::CommandExt;
                let effective_uid = unsafe { libc::geteuid() };
                let effective_gid = unsafe { libc::getegid() };
                if effective_uid != 0 {
                    anyhow::ensure!(
                        effective_uid == identity.uid && effective_gid == identity.gid,
                        "非 root 网关不能切换到请求的浏览器执行身份"
                    );
                    let group_count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
                    anyhow::ensure!(group_count >= 0, "无法读取浏览器执行身份的附加组");
                    let mut groups = vec![0 as libc::gid_t; group_count as usize];
                    if group_count > 0 {
                        anyhow::ensure!(
                            unsafe { libc::getgroups(group_count, groups.as_mut_ptr()) }
                                == group_count,
                            "无法读取浏览器执行身份的附加组"
                        );
                    }
                    anyhow::ensure!(
                        groups.iter().all(|group| *group == identity.gid),
                        "非 root 网关无法清除浏览器进程的附加组；拒绝扩大执行身份"
                    );
                }
                let uid = identity.uid;
                let gid = identity.gid;
                let clear_groups = effective_uid == 0;
                // SAFETY: only async-signal-safe credential syscalls run between
                // fork and exec. Clear inherited root supplementary groups before
                // setting the configured primary group and uid.
                unsafe {
                    cmd.pre_exec(move || {
                        if clear_groups && libc::setgroups(0, std::ptr::null()) != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        if libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            #[cfg(not(target_os = "linux"))]
            bail!("浏览器执行身份约束仅在 Linux 上受支持");
        }
        // The profile and browser-home are task-owned paths; the process must
        // never inherit the gateway's ambient working directory or secrets.
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (child, job) = spawn_browser(&mut cmd).context("启动受管浏览器进程失败")?;
        let request_policy = BrowserRequestPolicy {
            allow_network: policy.allow_network,
            workspace_root: profile.workspace_root.clone(),
        };
        let mut child = ChildGuard::new(child, job, profile)?;

        // 等待调试端口就绪（拿到浏览器级 WS 地址）
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_millis(750))
            .build()
        {
            Ok(client) => client,
            Err(error) => return Err(error.into()),
        };
        let base = format!("http://127.0.0.1:{port}");
        let setup = tokio::time::timeout_at(deadline, async {
            let browser_ws = loop {
                if tokio::time::Instant::now() >= deadline {
                    bail!("浏览器调试端口启动超时（{base}，{startup_timeout}s）");
                }
                if browser_child_exited(child.child_mut())? {
                    bail!("浏览器在调试端口就绪前退出");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Ok(r) = client.get(format!("{base}/json/version")).send().await {
                    if r.status().is_client_error() || r.status().is_server_error() {
                        bail!("CDP HTTP endpoint 返回 {}", r.status());
                    }
                    if r.status().is_success() {
                        let v: serde_json::Value =
                            r.json().await.unwrap_or(serde_json::Value::Null);
                        if let Some(u) = v.get("webSocketDebuggerUrl").and_then(|x| x.as_str()) {
                            let expected = format!("ws://127.0.0.1:{port}/");
                            if !u.starts_with(&expected) {
                                bail!("CDP WebSocket 地址不是本地 loopback：{u}");
                            }
                            break u.to_string();
                        }
                    }
                }
            };
            let (ws, _) =
                tokio::time::timeout_at(deadline, tokio_tungstenite::connect_async(&browser_ws))
                    .await
                    .context("CDP WebSocket 握手超时")?
                    .context("连接 CDP WebSocket 失败")?;
            Ok::<_, anyhow::Error>(ws)
        })
        .await
        .context("浏览器启动总截止时间超时")
        .and_then(|result| result);
        let ws = match setup {
            Ok(ws) => ws,
            Err(error) => {
                let diagnostic = child.cleanup();
                let cleanup_error = child
                    .cleanup_error()
                    .map(|error| format!("；清理错误：{error}"))
                    .unwrap_or_default();
                drop(child);
                let suffix = if diagnostic.is_empty() {
                    "诊断尾部：无启动输出".to_owned()
                } else {
                    format!("诊断尾部：{diagnostic}")
                };
                bail!("{error}；{suffix}{cleanup_error}");
            }
        };
        let cdp = CdpDispatcher::new(ws, download_dir.clone(), request_policy);
        let mut session = BrowserSession {
            process: child,
            downloads: cdp.downloads.clone(),
            allow_network: policy.allow_network,
            cdp,
            timeout_secs: cfg.timeout_secs.clamp(1, 60),
            session_id: None,
            active_tab_id: None,
            tabs: HashMap::new(),
            pending_dialogs: HashMap::new(),
            download_dir,
            workspace_download_dir,
            deferred_events: tokio::sync::Mutex::new(VecDeque::new()),
            element_references: HashMap::new(),
            navigation_epoch: 0,
        };
        // 使用启动时已有的页面目标，只有浏览器没有创建初始页面时才新建；
        // 这样会话初始只暴露一个页面，不把启动用 about:blank 误报成第二个标签页。
        let initialized = tokio::time::timeout_at(deadline, async {
            session
                .command(
                    "Target.setDiscoverTargets",
                    serde_json::json!({ "discover": true }),
                )
                .await?;
            let targets = session
                .command("Target.getTargets", serde_json::json!({}))
                .await?;
            let existing = targets
                .get("targetInfos")
                .and_then(serde_json::Value::as_array)
                .and_then(|items| {
                    items.iter().find(|item| {
                        item.get("type").and_then(serde_json::Value::as_str) == Some("page")
                    })
                });
            let (target_id, target_url, target_title, opener_target_id) =
                if let Some(existing) = existing {
                    (
                        existing
                            .get("targetId")
                            .and_then(serde_json::Value::as_str)
                            .context("已有页面目标缺少 targetId")?
                            .to_owned(),
                        existing
                            .get("url")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("about:blank")
                            .to_owned(),
                        existing
                            .get("title")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        existing
                            .get("openerId")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                    )
                } else {
                    let created = session
                        .command(
                            "Target.createTarget",
                            serde_json::json!({ "url": "about:blank" }),
                        )
                        .await?;
                    (
                        created
                            .get("targetId")
                            .and_then(|x| x.as_str())
                            .context("创建页面目标失败：无 targetId")?
                            .to_owned(),
                        "about:blank".to_owned(),
                        String::new(),
                        None,
                    )
                };
            let attached = session
                .command(
                    "Target.attachToTarget",
                    serde_json::json!({ "targetId": target_id, "flatten": true }),
                )
                .await
                .context("附加页面会话失败")?;
            let sid = attached
                .get("sessionId")
                .and_then(|x| x.as_str())
                .context("附加页面会话失败：无 sessionId")?
                .to_string();
            let tab_id = session.register_tab(
                &target_id,
                Some(&sid),
                opener_target_id.as_deref(),
                "page",
                &target_url,
                &target_title,
            )?;
            session.session_id = Some(sid);
            session.active_tab_id = Some(tab_id);
            session.enable_request_guard().await?;
            session
                .command("Page.enable", serde_json::json!({}))
                .await?;
            session
                .command(
                    "Page.setLifecycleEventsEnabled",
                    serde_json::json!({ "enabled": true }),
                )
                .await?;
            session
                .command_browser(
                    "Browser.setDownloadBehavior",
                    serde_json::json!({ "behavior": "deny", "eventsEnabled": true }),
                )
                .await?;
            session
                .command_browser(
                    "Target.setAutoAttach",
                    serde_json::json!({
                        "autoAttach": true,
                        "waitForDebuggerOnStart": true,
                        "flatten": true,
                        "filter": [
                            { "type": "page" },
                            { "type": "iframe" },
                            { "type": "worker" },
                            { "type": "service_worker" },
                            { "type": "shared_worker" },
                        ],
                    }),
                )
                .await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("浏览器 CDP 初始化超过启动总截止时间")
        .and_then(|result| result);
        if let Err(error) = initialized {
            let diagnostic = session.process.diagnostics();
            let suffix = if diagnostic.is_empty() {
                "诊断尾部：无启动输出".to_owned()
            } else {
                format!("诊断尾部：{diagnostic}")
            };
            let cleanup_error = session.shutdown().err();
            let cleanup_error = cleanup_error
                .map(|error| format!("；清理错误：{error}"))
                .unwrap_or_default();
            bail!("{error}；{suffix}{cleanup_error}");
        }
        Ok(session)
    }

    /// 发送 CDP 命令并等待同 id 响应（忽略中间事件）
    pub async fn command(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::ensure!(
            method.starts_with("Target.") || self.session_id.is_some(),
            "当前没有选中的浏览器标签页"
        );
        self.cdp
            .command(
                method,
                params,
                self.session_id.as_deref(),
                Duration::from_secs(self.timeout_secs),
            )
            .await
    }

    async fn command_browser(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        self.cdp
            .command(method, params, None, Duration::from_secs(self.timeout_secs))
            .await
    }

    async fn enable_request_guard(&mut self) -> anyhow::Result<()> {
        self.command(
            "Fetch.enable",
            serde_json::json!({
                "patterns": [{ "urlPattern": "*", "requestStage": "Request" }],
            }),
        )
        .await?;
        Ok(())
    }

    /// Next asynchronous CDP event, or None once the bounded dispatcher closes.
    pub async fn next_event(&self) -> Option<serde_json::Value> {
        if let Some(event) = self.deferred_events.lock().await.pop_front() {
            return Some(event);
        }
        self.cdp.next_event().await
    }

    /// Number of events dropped when the bounded queue was full.
    pub fn dropped_events(&self) -> usize {
        self.cdp.dropped_events()
    }

    fn take_dialog_from_event(
        event: &serde_json::Value,
        session_to_tab: &HashMap<String, String>,
    ) -> Option<BrowserDialog> {
        if event.get("method").and_then(serde_json::Value::as_str)
            != Some("Page.javascriptDialogOpening")
        {
            return None;
        }
        let session_id = event.get("sessionId").and_then(serde_json::Value::as_str)?;
        let tab_id = session_to_tab.get(session_id)?.clone();
        Some(BrowserDialog {
            tab_id,
            dialog_type: event
                .pointer("/params/type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            message: event
                .pointer("/params/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            default_prompt: event
                .pointer("/params/defaultPrompt")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
        })
    }

    fn capture_dialog_event(&mut self, event: &serde_json::Value) -> bool {
        let Some(session_id) = event.get("sessionId").and_then(serde_json::Value::as_str) else {
            return false;
        };
        let Some(tab_id) = self
            .tabs
            .values()
            .find(|tab| tab.session_id.as_deref() == Some(session_id))
            .map(|tab| tab.tab_id.clone())
        else {
            return false;
        };
        match event.get("method").and_then(serde_json::Value::as_str) {
            Some("Page.javascriptDialogOpening") => {
                let session_to_tab = HashMap::from([(session_id.to_owned(), tab_id)]);
                if let Some(dialog) = Self::take_dialog_from_event(event, &session_to_tab) {
                    self.pending_dialogs.insert(dialog.tab_id.clone(), dialog);
                    true
                } else {
                    false
                }
            }
            Some("Page.javascriptDialogClosed") => {
                self.pending_dialogs.remove(&tab_id);
                true
            }
            _ => false,
        }
    }

    async fn defer_event(&self, event: serde_json::Value) {
        let mut deferred = self.deferred_events.lock().await;
        if deferred.len() < MAX_CDP_EVENTS {
            deferred.push_back(event);
        } else {
            increment_event_overflow(&self.cdp.event_overflow);
        }
    }

    async fn drain_dialog_events(&mut self) {
        let deferred = std::mem::take(&mut *self.deferred_events.lock().await);
        let mut retained = VecDeque::new();
        for event in deferred {
            if !self.capture_dialog_event(&event) {
                retained.push_back(event);
            }
        }
        while let Some(event) = self.cdp.try_next_event().await {
            if !self.capture_dialog_event(&event) {
                if retained.len() < MAX_CDP_EVENTS {
                    retained.push_back(event);
                } else {
                    increment_event_overflow(&self.cdp.event_overflow);
                }
            }
        }
        let mut deferred = self.deferred_events.lock().await;
        let previous = std::mem::take(&mut *deferred);
        retained.extend(previous);
        *deferred = retained.into_iter().take(MAX_CDP_EVENTS).collect();
    }

    pub async fn list_dialogs(&mut self, wait: Duration) -> anyhow::Result<serde_json::Value> {
        let bounded_wait = wait
            .min(Duration::from_millis(500))
            .min(self.operation_timeout());
        self.drain_dialog_events().await;
        let deadline = tokio::time::Instant::now() + bounded_wait;
        while self.pending_dialogs.is_empty() && tokio::time::Instant::now() < deadline {
            let event = match tokio::time::timeout_at(deadline, self.cdp.next_event()).await {
                Ok(Some(event)) => event,
                Ok(None) | Err(_) => break,
            };
            if !self.capture_dialog_event(&event) {
                self.defer_event(event).await;
            }
        }
        self.drain_dialog_events().await;
        let mut dialogs: Vec<serde_json::Value> = self
            .pending_dialogs
            .values()
            .map(|dialog| {
                serde_json::json!({
                    "tabId": dialog.tab_id,
                    "type": dialog.dialog_type,
                    "message": dialog.message,
                    "defaultPrompt": dialog.default_prompt,
                })
            })
            .collect();
        dialogs.sort_by(|left, right| {
            left.get("tabId")
                .and_then(serde_json::Value::as_str)
                .cmp(&right.get("tabId").and_then(serde_json::Value::as_str))
        });
        Ok(serde_json::json!({ "dialogs": dialogs }))
    }

    pub async fn handle_dialog(
        &mut self,
        action: &str,
        tab_id: Option<&str>,
        prompt_text: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        if action == "list" {
            return self.list_dialogs(Duration::from_millis(500)).await;
        }
        anyhow::ensure!(
            matches!(action, "accept" | "dismiss"),
            "action 必须是 list、accept 或 dismiss"
        );
        self.list_dialogs(Duration::from_millis(250)).await?;
        let selected = if let Some(tab_id) = tab_id {
            self.pending_dialogs.get(tab_id).cloned()
        } else if self.pending_dialogs.len() == 1 {
            self.pending_dialogs.values().next().cloned()
        } else {
            None
        }
        .context(if self.pending_dialogs.is_empty() {
            "当前没有待处理的网页对话框"
        } else {
            "存在多个或未匹配的网页对话框，请提供 tabId"
        })?;
        if !matches!(
            selected.dialog_type.as_str(),
            "alert" | "confirm" | "prompt" | "beforeunload"
        ) {
            bail!("不支持的网页对话框类型：{}", selected.dialog_type);
        }
        anyhow::ensure!(
            self.tabs.contains_key(&selected.tab_id),
            "网页对话框所属标签页已关闭"
        );
        anyhow::ensure!(
            prompt_text.is_none() || (action == "accept" && selected.dialog_type == "prompt"),
            "promptText 仅适用于 accept prompt"
        );
        if let Some(prompt_text) = prompt_text {
            anyhow::ensure!(
                prompt_text.chars().count() <= 4096,
                "promptText 超过 4096 字符上限"
            );
        }
        if self.active_tab_id.as_deref() != Some(selected.tab_id.as_str()) {
            let tab = self
                .tabs
                .get(&selected.tab_id)
                .cloned()
                .context("网页对话框所属标签页已关闭")?;
            let session_id = tab
                .session_id
                .clone()
                .context("网页对话框所属页面没有可用 CDP session")?;
            self.command(
                "Target.activateTarget",
                serde_json::json!({ "targetId": tab.target_id }),
            )
            .await?;
            self.session_id = Some(session_id);
            self.active_tab_id = Some(selected.tab_id.clone());
            self.navigation_epoch = self.navigation_epoch.saturating_add(1);
            self.element_references.clear();
        }
        let mut params = serde_json::json!({ "accept": action == "accept" });
        if selected.dialog_type == "prompt" && action == "accept" {
            if let Some(prompt_text) = prompt_text {
                params["promptText"] = serde_json::Value::String(prompt_text.to_owned());
            }
        }
        self.command("Page.handleJavaScriptDialog", params).await?;
        self.pending_dialogs.remove(&selected.tab_id);
        Ok(serde_json::json!({
            "handled": true,
            "action": action,
            "type": selected.dialog_type,
            "tabId": selected.tab_id,
            "message": selected.message,
        }))
    }

    fn download_summary(download: &BrowserDownload) -> serde_json::Value {
        let file_name = download
            .saved_path
            .as_deref()
            .and_then(|path| path.strip_prefix("downloads/"))
            .map(str::to_owned)
            .or_else(|| download.name_override.clone())
            .unwrap_or_else(|| {
                safe_download_filename(&download.suggested_filename, true)
                    .unwrap_or_else(|_| "download.bin".to_owned())
            });
        let state = if download.state == "completed" && download.saved_path.is_none() {
            "verifying"
        } else {
            &download.state
        };
        serde_json::json!({
            "downloadId": download.guid,
            "tabId": download.tab_id,
            "state": state,
            "receivedBytes": download.received_bytes,
            "totalBytes": download.total_bytes,
            "fileName": file_name,
            "path": download.saved_path,
            "sha256": download.sha256,
            "error": download.error,
        })
    }

    fn selected_download_id(&self, download_id: Option<&str>) -> anyhow::Result<Option<String>> {
        let downloads = self.downloads.lock();
        if let Some(download_id) = download_id {
            anyhow::ensure!(safe_download_guid(download_id), "downloadId 格式无效");
            anyhow::ensure!(
                downloads.records.contains_key(download_id),
                "当前浏览器会话中没有该下载"
            );
            return Ok(Some(download_id.to_owned()));
        }
        let after_sequence = downloads.request_after_sequence;
        let eligible = |download: &&BrowserDownload| {
            after_sequence.is_none_or(|sequence| download.sequence > sequence)
        };
        let active: Vec<&String> = downloads
            .records
            .iter()
            .filter(|(_, download)| download.state == "inProgress" && eligible(download))
            .map(|(guid, _)| guid)
            .collect();
        match active.as_slice() {
            [guid] => Ok(Some((*guid).clone())),
            [_, _, ..] => bail!("存在多个进行中的下载，请提供 downloadId"),
            [] => Ok(downloads
                .records
                .values()
                .filter(eligible)
                .max_by_key(|download| download.sequence)
                .map(|download| download.guid.clone())),
        }
    }

    async fn finalize_download(
        &mut self,
        guid: &str,
        operation_deadline: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        if !safe_download_guid(guid) {
            bail!("下载标识格式无效");
        }
        let Some(download) = self.downloads.lock().records.get(guid).cloned() else {
            bail!("下载记录不存在");
        };
        anyhow::ensure!(
            download.state == "completed" && download.error.is_none(),
            "只能登记已确认完成的下载"
        );
        let source = self.download_dir.join(guid);
        let deadline =
            operation_deadline.min(tokio::time::Instant::now() + Duration::from_millis(750));
        while !source.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(25)),
            )
            .await;
        }
        if !source.exists() && tokio::time::Instant::now() >= operation_deadline {
            return Ok(());
        }
        let result = (|| -> anyhow::Result<(String, u64, String)> {
            let mut source_file =
                open_download_source(&source).context("下载完成事件后无法安全打开浏览器文件")?;
            let metadata = source_file.metadata()?;
            anyhow::ensure!(metadata.is_file(), "浏览器下载结果不是普通文件");
            let bytes = metadata.len();
            anyhow::ensure!(
                bytes <= MAX_BROWSER_DOWNLOAD_BYTES,
                "下载超过 {} 字节上限",
                MAX_BROWSER_DOWNLOAD_BYTES
            );
            anyhow::ensure!(
                download.received_bytes == bytes,
                "下载文件大小与 CDP 完成回执不一致"
            );
            anyhow::ensure!(
                download.total_bytes.is_none_or(|total| total == bytes),
                "下载文件大小与 CDP 总字节数不一致"
            );
            ensure_real_directory(&self.workspace_download_dir)?;
            let mut publication = DownloadPublication::create(&self.workspace_download_dir)?;
            let mut hasher = Sha256::new();
            let mut buffer = [0_u8; 16 * 1024];
            let mut copied = 0_u64;
            loop {
                anyhow::ensure!(
                    tokio::time::Instant::now() < operation_deadline,
                    "下载文件校验超过等待期限"
                );
                let read = source_file.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                copied += read as u64;
                anyhow::ensure!(
                    copied <= MAX_BROWSER_DOWNLOAD_BYTES,
                    "下载超过 {MAX_BROWSER_DOWNLOAD_BYTES} 字节上限"
                );
                hasher.update(&buffer[..read]);
                publication.file.write_all(&buffer[..read])?;
            }
            anyhow::ensure!(copied == bytes, "下载文件在校验期间发生大小变化");
            publication.file.sync_all()?;
            let sha256 = hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let requested_name = download
                .name_override
                .as_deref()
                .unwrap_or(&download.suggested_filename);
            let safe_name =
                safe_download_filename(requested_name, download.name_override.is_none())?;
            for suffix in 0..1000 {
                let filename = download_filename_with_suffix(&safe_name, suffix);
                match publication.publish(&filename) {
                    Ok(()) => {
                        return Ok((filename, bytes, sha256));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            bail!("无法分配不覆盖既有文件的下载文件名")
        })();
        match result {
            Ok((filename, bytes, sha256)) => {
                if let Some(download) = self.downloads.lock().records.get_mut(guid) {
                    download.saved_path = Some(format!("downloads/{filename}"));
                    download.sha256 = Some(sha256);
                    download.received_bytes = bytes;
                }
                remove_download_temp(&self.download_dir, guid);
            }
            Err(error) => {
                remove_download_temp(&self.download_dir, guid);
                if let Some(download) = self.downloads.lock().records.get_mut(guid) {
                    download.state = "rejected".to_owned();
                    download.error = Some(error.to_string());
                }
            }
        }
        Ok(())
    }

    pub async fn download_action(
        &mut self,
        action: &str,
        download_id: Option<&str>,
        filename: Option<&str>,
        timeout: Duration,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::ensure!(
            matches!(action, "prepare" | "list" | "wait" | "cancel"),
            "download action 必须是 prepare、list、wait 或 cancel"
        );
        anyhow::ensure!(
            filename.is_none() || action == "prepare",
            "filename 仅可用于 download action=prepare"
        );
        if action == "prepare" {
            anyhow::ensure!(download_id.is_none(), "prepare 不接受 downloadId");
            let name_override = filename
                .map(|name| safe_download_filename(name, false))
                .transpose()?;
            let tab_id = self
                .active_tab_id
                .clone()
                .context("请先选择下载所属标签页")?;
            let frame_id = self.main_frame_version().await?.0;
            ensure_real_directory(&self.workspace_download_dir)?;
            let cdp = self.cdp.clone();
            let _control = cdp.download_control.lock().await;
            {
                let mut downloads = self.downloads.lock();
                anyhow::ensure!(
                    downloads.arm.is_none()
                        && !downloads
                            .records
                            .values()
                            .any(|download| download.state == "inProgress"),
                    "当前已有已准备或进行中的下载"
                );
                downloads.deny_needed = false;
                downloads.request_after_sequence = Some(downloads.sequence);
                downloads.arm = Some(BrowserDownloadArm {
                    tab_id,
                    frame_id,
                    filename: name_override,
                    deadline: tokio::time::Instant::now() + MAX_BROWSER_DOWNLOAD_ARM,
                });
            }
            let download_path = self
                .download_dir
                .to_str()
                .context("浏览器下载目录路径必须能表示为 UTF-8")?;
            let prepared = self
                .command_browser(
                    "Browser.setDownloadBehavior",
                    serde_json::json!({
                        "behavior": "allowAndName",
                        "downloadPath": download_path,
                        "eventsEnabled": true,
                    }),
                )
                .await;
            if let Err(error) = prepared {
                let mut downloads = self.downloads.lock();
                downloads.arm = None;
                downloads.deny_needed = true;
                return Err(error);
            }
            return Ok(serde_json::json!({
                "prepared": true,
                "expiresInMs": MAX_BROWSER_DOWNLOAD_ARM.as_millis(),
                "maxBytes": MAX_BROWSER_DOWNLOAD_BYTES,
                "maxDurationMs": MAX_BROWSER_DOWNLOAD_TIME.as_millis(),
            }));
        }
        if action == "list" {
            if let Some(guid) = download_id {
                self.selected_download_id(Some(guid))?;
                let downloads = self.downloads.lock();
                return Ok(Self::download_summary(
                    downloads.records.get(guid).context("下载记录已回收")?,
                ));
            }
            return Ok(self.download_list_result());
        }
        let wait = self.bounded_wait(timeout);
        let deadline = tokio::time::Instant::now()
            + if action == "cancel" {
                wait.min(Duration::from_secs(3))
            } else {
                wait
            };
        if action == "cancel" {
            let guid = self
                .selected_download_id(download_id)?
                .context("当前没有可取消的下载")?;
            let active = self
                .downloads
                .lock()
                .records
                .get(&guid)
                .is_some_and(|download| download.state == "inProgress");
            anyhow::ensure!(active, "只有进行中的下载可以取消");
            tokio::time::timeout_at(
                deadline,
                self.command_browser(
                    "Browser.cancelDownload",
                    serde_json::json!({ "guid": guid }),
                ),
            )
            .await
            .context("取消下载命令超过截止时间")??;
            loop {
                let download = self
                    .downloads
                    .lock()
                    .records
                    .get(&guid)
                    .cloned()
                    .context("下载记录已回收")?;
                if download.state != "inProgress" {
                    if matches!(download.state.as_str(), "canceled" | "rejected") {
                        remove_download_temp(&self.download_dir, &guid);
                    }
                    return Ok(Self::download_summary(&download));
                }
                if tokio::time::Instant::now() >= deadline {
                    bail!("已请求取消，但未在期限内确认下载终止");
                }
                tokio::time::sleep_until(
                    deadline.min(tokio::time::Instant::now() + Duration::from_millis(25)),
                )
                .await;
            }
        }

        loop {
            if let Some(guid) = self.selected_download_id(download_id)? {
                let mut download = self
                    .downloads
                    .lock()
                    .records
                    .get(&guid)
                    .cloned()
                    .context("下载记录已回收")?;
                if download.state == "completed" && download.saved_path.is_none() {
                    self.finalize_download(&guid, deadline).await?;
                    download = self
                        .downloads
                        .lock()
                        .records
                        .get(&guid)
                        .cloned()
                        .context("下载记录已回收")?;
                }
                if download.state != "inProgress"
                    && !(download.state == "completed" && download.saved_path.is_none())
                {
                    return Ok(Self::download_summary(&download));
                }
            }
            if let Some(reason) = self.cdp.disconnected.borrow().clone() {
                bail!("下载状态不可确认：{reason}");
            }
            if tokio::time::Instant::now() >= deadline {
                if let Some(guid) = self.selected_download_id(download_id)? {
                    let downloads = self.downloads.lock();
                    let mut result = Self::download_summary(
                        downloads.records.get(&guid).context("下载记录已回收")?,
                    );
                    result["timedOut"] = serde_json::Value::Bool(true);
                    return Ok(result);
                }
                let mut result = self.download_list_result();
                result["timedOut"] = serde_json::Value::Bool(true);
                return Ok(result);
            }
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(25)),
            )
            .await;
        }
    }

    fn download_list_result(&self) -> serde_json::Value {
        let state = self.downloads.lock();
        let mut downloads: Vec<serde_json::Value> =
            state.records.values().map(Self::download_summary).collect();
        downloads.sort_by(|left, right| {
            left.get("downloadId")
                .and_then(serde_json::Value::as_str)
                .cmp(&right.get("downloadId").and_then(serde_json::Value::as_str))
        });
        serde_json::json!({
            "downloads": downloads,
            "maxBytes": MAX_BROWSER_DOWNLOAD_BYTES,
            "prepared": state.arm.as_ref().is_some_and(|arm| tokio::time::Instant::now() < arm.deadline),
        })
    }

    fn register_tab(
        &mut self,
        target_id: &str,
        session_id: Option<&str>,
        opener_target_id: Option<&str>,
        target_type: &str,
        url: &str,
        title: &str,
    ) -> anyhow::Result<String> {
        if let Some(existing_id) = self
            .tabs
            .iter()
            .find(|(_, tab)| tab.target_id == target_id)
            .map(|(tab_id, _)| tab_id.clone())
        {
            if let Some(tab) = self.tabs.get_mut(&existing_id) {
                if let Some(session_id) = session_id {
                    tab.session_id = Some(session_id.to_owned());
                }
                if let Some(opener_target_id) = opener_target_id {
                    tab.opener_target_id = Some(opener_target_id.to_owned());
                }
                if !target_type.is_empty() {
                    tab.target_type = target_type.to_owned();
                }
                if !url.is_empty() {
                    tab.url = url.to_owned();
                }
                if !title.is_empty() {
                    tab.title = title.to_owned();
                }
            }
            return Ok(existing_id);
        }
        anyhow::ensure!(
            self.tabs.len() < MAX_BROWSER_TABS,
            "浏览器标签页已达到 {MAX_BROWSER_TABS} 个上限"
        );
        let tab_id = uuid::Uuid::new_v4().simple().to_string();
        self.tabs.insert(
            tab_id.clone(),
            BrowserTab {
                tab_id: tab_id.clone(),
                target_id: target_id.to_owned(),
                session_id: session_id.map(str::to_owned),
                opener_target_id: opener_target_id.map(str::to_owned),
                target_type: target_type.to_owned(),
                url: url.to_owned(),
                title: title.to_owned(),
            },
        );
        Ok(tab_id)
    }

    fn tab_summary(&self, tab: &BrowserTab) -> serde_json::Value {
        let opener_tab_id = tab.opener_target_id.as_deref().and_then(|target_id| {
            self.tabs
                .values()
                .find(|candidate| candidate.target_id == target_id)
                .map(|candidate| candidate.tab_id.clone())
        });
        serde_json::json!({
            "tabId": tab.tab_id,
            "type": tab.target_type,
            "url": tab.url,
            "title": tab.title,
            "active": self.active_tab_id.as_deref() == Some(tab.tab_id.as_str()),
            "attached": tab.session_id.is_some(),
            "isPopup": tab.opener_target_id.is_some(),
            "openerTabId": opener_tab_id,
        })
    }

    async fn sync_tabs(&mut self) -> anyhow::Result<()> {
        let response = self
            .command("Target.getTargets", serde_json::json!({}))
            .await?;
        let infos = response
            .get("targetInfos")
            .and_then(serde_json::Value::as_array)
            .context("Target.getTargets 响应缺少 targetInfos")?;
        let mut discovered = Vec::new();
        for info in infos {
            if info.get("type").and_then(serde_json::Value::as_str) != Some("page") {
                continue;
            }
            let target_id = info
                .get("targetId")
                .and_then(serde_json::Value::as_str)
                .context("页面目标缺少 targetId")?;
            discovered.push((
                target_id.to_owned(),
                info.get("openerId")
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
                info.get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("page")
                    .to_owned(),
                info.get("url")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                info.get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ));
        }
        anyhow::ensure!(
            discovered.len() <= MAX_BROWSER_TABS,
            "浏览器页面目标超过 {MAX_BROWSER_TABS} 个上限"
        );
        let seen: HashSet<String> = discovered
            .iter()
            .map(|(target_id, _, _, _, _)| target_id.clone())
            .collect();
        for (target_id, opener, target_type, url, title) in discovered {
            self.register_tab(
                &target_id,
                None,
                opener.as_deref(),
                &target_type,
                &url,
                &title,
            )?;
        }
        let stale: Vec<String> = self
            .tabs
            .iter()
            .filter(|(_, tab)| !seen.contains(&tab.target_id))
            .map(|(tab_id, _)| tab_id.clone())
            .collect();
        let active_was_removed = self
            .active_tab_id
            .as_ref()
            .is_some_and(|tab_id| stale.iter().any(|removed| removed == tab_id));
        for tab_id in stale {
            self.tabs.remove(&tab_id);
            self.pending_dialogs.remove(&tab_id);
        }
        if active_was_removed {
            self.active_tab_id = None;
            self.session_id = None;
            self.navigation_epoch = self.navigation_epoch.saturating_add(1);
            self.element_references.clear();
        }
        Ok(())
    }

    async fn wait_for_target_closed(&mut self, target_id: &str) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + self.operation_timeout();
        loop {
            let response = tokio::time::timeout_at(
                deadline,
                self.command("Target.getTargets", serde_json::json!({})),
            )
            .await
            .context("等待标签页关闭超过操作时限")??;
            let infos = response
                .get("targetInfos")
                .and_then(serde_json::Value::as_array)
                .context("Target.getTargets 响应缺少 targetInfos")?;
            let remains = infos.iter().any(|info| {
                info.get("targetId").and_then(serde_json::Value::as_str) == Some(target_id)
            });
            if !remains {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "浏览器未在操作时限内确认标签页已关闭"
            );
        }
    }

    async fn activate_tab(&mut self, tab_id: &str) -> anyhow::Result<()> {
        let tab = self
            .tabs
            .get(tab_id)
            .cloned()
            .context("tabId 不属于当前浏览器会话或页面已关闭")?;
        let session_id = if let Some(session_id) = tab.session_id {
            session_id
        } else {
            let attached = self
                .command(
                    "Target.attachToTarget",
                    serde_json::json!({ "targetId": tab.target_id, "flatten": true }),
                )
                .await
                .map_err(|error| {
                    anyhow::anyhow!("附加标签页失败（targetId={}）：{error}", tab.target_id)
                })?;
            let session_id = attached
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .context("附加标签页失败：无 sessionId")?
                .to_owned();
            if let Some(current) = self.tabs.get_mut(tab_id) {
                current.session_id = Some(session_id.clone());
            }
            session_id
        };
        self.command(
            "Target.activateTarget",
            serde_json::json!({ "targetId": tab.target_id }),
        )
        .await?;
        let switched = self.active_tab_id.as_deref() != Some(tab_id);
        self.session_id = Some(session_id);
        self.active_tab_id = Some(tab_id.to_owned());
        if switched {
            self.navigation_epoch = self.navigation_epoch.saturating_add(1);
            self.element_references.clear();
        }
        self.enable_request_guard().await?;
        self.command("Page.enable", serde_json::json!({})).await?;
        self.command(
            "Page.setLifecycleEventsEnabled",
            serde_json::json!({ "enabled": true }),
        )
        .await?;
        Ok(())
    }

    pub async fn list_tabs(&mut self) -> anyhow::Result<serde_json::Value> {
        self.sync_tabs().await?;
        let mut tabs: Vec<serde_json::Value> = self
            .tabs
            .values()
            .map(|tab| self.tab_summary(tab))
            .collect();
        tabs.sort_by(|left, right| {
            left.get("tabId")
                .and_then(serde_json::Value::as_str)
                .cmp(&right.get("tabId").and_then(serde_json::Value::as_str))
        });
        let popup_count = tabs
            .iter()
            .filter(|tab| tab.get("isPopup") == Some(&serde_json::Value::Bool(true)))
            .count();
        Ok(serde_json::json!({
            "activeTabId": self.active_tab_id,
            "tabs": tabs,
            "popupCount": popup_count,
        }))
    }

    pub async fn open_tab(&mut self, url: &str) -> anyhow::Result<serde_json::Value> {
        let url = url.trim();
        anyhow::ensure!(
            url.starts_with("http://")
                || url.starts_with("https://")
                || url.starts_with("file://")
                || url.starts_with("about:"),
            "url 需以 http(s)://、file:// 或 about: 开头"
        );
        self.validate_navigation_url(url)?;
        self.sync_tabs().await?;
        anyhow::ensure!(
            self.tabs.len() < MAX_BROWSER_TABS,
            "浏览器标签页已达到 {MAX_BROWSER_TABS} 个上限"
        );
        let created = self
            .command(
                "Target.createTarget",
                serde_json::json!({ "url": "about:blank", "background": false }),
            )
            .await?;
        let target_id = created
            .get("targetId")
            .and_then(serde_json::Value::as_str)
            .context("创建标签页失败：无 targetId")?
            .to_owned();
        let tab_id = self.register_tab(&target_id, None, None, "page", "about:blank", "")?;
        self.sync_tabs().await?;
        self.activate_tab(&tab_id).await?;
        self.navigate(url).await?;
        self.sync_tabs().await?;
        self.tabs
            .get(&tab_id)
            .map(|tab| self.tab_summary(tab))
            .context("新标签页创建后已消失")
    }

    pub async fn select_tab(&mut self, tab_id: &str) -> anyhow::Result<serde_json::Value> {
        anyhow::ensure!(!tab_id.trim().is_empty(), "select_tab 需要 tabId");
        self.sync_tabs().await?;
        anyhow::ensure!(
            self.tabs.contains_key(tab_id),
            "tabId 不属于当前浏览器会话或页面已关闭"
        );
        self.activate_tab(tab_id).await?;
        self.sync_tabs().await?;
        self.tabs
            .get(tab_id)
            .map(|tab| self.tab_summary(tab))
            .context("选中的标签页已关闭")
    }

    pub async fn close_tab(&mut self, tab_id: &str) -> anyhow::Result<serde_json::Value> {
        anyhow::ensure!(!tab_id.trim().is_empty(), "close_tab 需要 tabId");
        self.sync_tabs().await?;
        let tab = self
            .tabs
            .get(tab_id)
            .cloned()
            .context("tabId 不属于当前浏览器会话或页面已关闭")?;
        let response = self
            .command(
                "Target.closeTarget",
                serde_json::json!({ "targetId": tab.target_id }),
            )
            .await?;
        anyhow::ensure!(
            response.get("success").and_then(serde_json::Value::as_bool) != Some(false),
            "浏览器未确认关闭标签页"
        );
        self.wait_for_target_closed(&tab.target_id).await?;
        let was_active = self.active_tab_id.as_deref() == Some(tab_id);
        self.tabs.remove(tab_id);
        self.pending_dialogs.remove(tab_id);
        if was_active {
            self.active_tab_id = None;
            self.session_id = None;
            self.navigation_epoch = self.navigation_epoch.saturating_add(1);
            self.element_references.clear();
        }
        self.sync_tabs().await?;
        if was_active {
            let next = self.tabs.keys().min().cloned();
            if let Some(next) = next {
                self.activate_tab(&next).await?;
            }
        }
        Ok(serde_json::json!({
            "closedTabId": tab_id,
            "activeTabId": self.active_tab_id,
            "remaining": self.tabs.len(),
        }))
    }

    async fn main_frame_version(&mut self) -> anyhow::Result<(String, String, usize)> {
        let response = self
            .command("Page.getFrameTree", serde_json::json!({}))
            .await?;
        let tree = response
            .get("frameTree")
            .context("CDP frame tree 响应缺少 frameTree")?;
        let frame = tree.get("frame").context("CDP frame tree 缺少主 frame")?;
        let frame_id = frame
            .get("id")
            .and_then(serde_json::Value::as_str)
            .context("CDP 主 frame 缺少 id")?
            .to_owned();
        let loader_id = frame
            .get("loaderId")
            .and_then(serde_json::Value::as_str)
            .context("CDP 主 frame 缺少文档 loaderId")?
            .to_owned();
        Ok((frame_id, loader_id, count_child_frames(tree)))
    }

    fn remember_element(
        &mut self,
        version: &(String, String, usize),
        element: &serde_json::Value,
    ) -> anyhow::Result<String> {
        let tab_id = self
            .active_tab_id
            .clone()
            .context("当前没有选中的浏览器标签页")?;
        if self.element_references.len() >= MAX_ELEMENT_REFERENCES {
            // Bound per-session memory. Evicted references fail closed as stale.
            self.element_references.clear();
        }
        let selector = element
            .get("selector")
            .and_then(serde_json::Value::as_str)
            .context("定位结果缺少 selector")?;
        let node_key = element
            .get("nodeKey")
            .and_then(serde_json::Value::as_str)
            .context("定位结果缺少 DOM 节点版本")?;
        let page_revision = element
            .get("pageRevision")
            .and_then(serde_json::Value::as_u64)
            .context("定位结果缺少 DOM 文档版本")?;
        let role = element
            .get("role")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let name = element
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        // Preserve UUID separators so generic inline-secret redaction does not
        // mistake this opaque capability handle for a 32-char hex credential.
        let id = uuid::Uuid::new_v4().to_string();
        self.element_references.insert(
            id.clone(),
            BrowserElementReference {
                tab_id,
                frame_id: version.0.clone(),
                loader_id: version.1.clone(),
                navigation_epoch: self.navigation_epoch,
                page_revision,
                node_key: node_key.to_owned(),
                selector: selector.to_owned(),
                role: role.to_owned(),
                name: name.to_owned(),
            },
        );
        Ok(id)
    }

    /// Return accessible summaries and opaque references tied to the main
    /// frame/document loader. Child-frame contents are explicitly not exposed.
    pub async fn observe_page(&mut self) -> anyhow::Result<serde_json::Value> {
        let version = self.main_frame_version().await?;
        let url = self.current_url().await?;
        let title = self.eval("document.title").await?;
        let expression = format!(
            "JSON.stringify((() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const nodes = api.interactive(); return {{ total: nodes.length, pageRevision: window[Symbol.for('__exmachina_browser_node_store__')].revision, elements: nodes.slice(0, 501).map(api.describe) }}; }})())"
        );
        let result: serde_json::Value = serde_json::from_str(&self.eval(&expression).await?)
            .context("页面可交互元素观察结果格式错误")?;
        let page_revision = result
            .get("pageRevision")
            .and_then(serde_json::Value::as_u64)
            .context("页面观察结果缺少 DOM 文档版本")?;
        let total = result
            .get("total")
            .and_then(serde_json::Value::as_u64)
            .context("页面观察结果缺少元素总数")? as usize;
        let elements = result
            .get("elements")
            .and_then(serde_json::Value::as_array)
            .context("页面观察结果缺少元素列表")?
            .clone();
        let final_version = self.main_frame_version().await?;
        anyhow::ensure!(
            final_version.0 == version.0 && final_version.1 == version.1,
            "观察期间页面文档已导航，请重新观察"
        );
        let current_revision = self
            .eval("String(window[Symbol.for('__exmachina_browser_node_store__')].revision)")
            .await?
            .parse::<u64>()
            .context("无法验证页面 DOM 是否在观察期间变化")?;
        anyhow::ensure!(
            current_revision == page_revision,
            "观察期间页面 DOM 已变化，请重新观察"
        );
        let count = elements.len().min(100);
        if self.element_references.len().saturating_add(count) >= MAX_ELEMENT_REFERENCES {
            // Clear once before issuing this batch so the returned references
            // remain mutually valid even when the old cache was nearly full.
            self.element_references.clear();
        }
        let mut observed = Vec::new();
        for mut element in elements.into_iter().take(100) {
            let reference = self.remember_element(&version, &element)?;
            element
                .as_object_mut()
                .context("元素观察结果不是对象")?
                .remove("selector");
            element
                .as_object_mut()
                .context("元素观察结果不是对象")?
                .remove("nodeKey");
            element
                .as_object_mut()
                .context("元素观察结果不是对象")?
                .remove("pageRevision");
            element["ref"] = serde_json::Value::String(reference);
            observed.push(element);
        }
        Ok(serde_json::json!({
            "url": url,
            "title": title,
            "frameId": version.0,
            "documentId": version.1,
            "frameSupport": "main_frame_only",
            "unsupportedChildFrames": version.2,
            "elements": observed,
            "totalElements": total,
            "truncated": total > 100,
        }))
    }

    /// Find exactly one element by exact role/name, text substring and/or CSS
    /// selector. No match and ambiguous matches are both explicit failures.
    pub async fn locate_element(
        &mut self,
        role: Option<&str>,
        name: Option<&str>,
        text: Option<&str>,
        selector: Option<&str>,
        frame_id: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::ensure!(
            role.is_some() || name.is_some() || text.is_some() || selector.is_some(),
            "定位至少需要 role、name、text 或 selector"
        );
        validate_locator(role, name, text, selector)?;
        let version = self.main_frame_version().await?;
        if let Some(requested_frame) = frame_id {
            anyhow::ensure!(
                requested_frame == version.0,
                "暂不支持子 frame 定位；当前仅支持主 frame（requested frameId={requested_frame}）"
            );
        }
        let matches = self.element_matches(role, name, text, selector).await?;
        match matches.as_slice() {
            [] => bail!("元素定位未命中；请重新观察页面并调整 role/name/text/selector"),
            [element] => {
                let after_version = self.main_frame_version().await?;
                anyhow::ensure!(
                    after_version.0 == version.0 && after_version.1 == version.1,
                    "定位期间页面文档已导航，请重新观察"
                );
                let current_revision = self
                    .eval("String(window[Symbol.for('__exmachina_browser_node_store__')].revision)")
                    .await?
                    .parse::<u64>()
                    .context("无法验证定位期间页面 DOM 是否变化")?;
                anyhow::ensure!(
                    element
                        .get("pageRevision")
                        .and_then(serde_json::Value::as_u64)
                        == Some(current_revision),
                    "定位期间页面 DOM 已变化，请重新定位"
                );
                let reference = self.remember_element(&version, element)?;
                let mut public_element = element.clone();
                if let Some(object) = public_element.as_object_mut() {
                    object.remove("selector");
                    object.remove("nodeKey");
                    object.remove("pageRevision");
                }
                Ok(serde_json::json!({
                    "ref": reference,
                    "frameId": version.0,
                    "documentId": version.1,
                    "element": public_element,
                    "frameSupport": "main_frame_only",
                    "unsupportedChildFrames": version.2,
                }))
            }
            many => bail!(
                "元素定位不唯一，匹配到 {} 个；请增加 role/name/text/selector 限定",
                many.len()
            ),
        }
    }

    async fn element_matches(
        &mut self,
        role: Option<&str>,
        name: Option<&str>,
        text: Option<&str>,
        selector: Option<&str>,
    ) -> anyhow::Result<Vec<serde_json::Value>> {
        validate_locator(role, name, text, selector)?;
        let selector = serde_json::to_string(&selector)?;
        let role = serde_json::to_string(&role)?;
        let name = serde_json::to_string(&name)?;
        let text = serde_json::to_string(&text)?;
        let expression = format!(
            "JSON.stringify((() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const selector = {selector}; const role = {role}; const name = {name}; const text = {text}; const candidates = selector ? api.select(selector) : api.interactive(); return candidates.map(api.describe).filter(item => (!role || item.role === role) && (!name || item.name === name) && (!text || item.text.includes(text))).slice(0, 2); }})())"
        );
        serde_json::from_str(&self.eval(&expression).await?).context("元素定位结果格式错误")
    }

    /// Validate a previously issued reference immediately before an action.
    /// Returns fresh state only when frame, document, locator and semantics
    /// still match; this method is also used by later click/fill operations.
    pub async fn resolve_element_reference(
        &mut self,
        reference: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let reference = self
            .element_references
            .get(reference)
            .cloned()
            .context("元素引用不存在或已过期，请重新观察页面")?;
        let version = self.main_frame_version().await?;
        anyhow::ensure!(
            self.active_tab_id.as_deref() == Some(reference.tab_id.as_str())
                && version.0 == reference.frame_id
                && version.1 == reference.loader_id
                && self.navigation_epoch == reference.navigation_epoch,
            "元素引用已过期：frame/document 版本已变化，请重新观察页面"
        );
        let mut matches = self
            .element_matches(None, None, None, Some(&reference.selector))
            .await?;
        anyhow::ensure!(
            matches.len() == 1,
            "元素引用已失效：原定位不再唯一命中，请重新观察页面"
        );
        let element = matches.pop().expect("已校验唯一元素");
        anyhow::ensure!(
            element.get("role").and_then(serde_json::Value::as_str)
                == Some(reference.role.as_str())
                && element.get("name").and_then(serde_json::Value::as_str)
                    == Some(reference.name.as_str())
                && element.get("nodeKey").and_then(serde_json::Value::as_str)
                    == Some(reference.node_key.as_str())
                && element
                    .get("pageRevision")
                    .and_then(serde_json::Value::as_u64)
                    == Some(reference.page_revision),
            "元素引用已失效：元素语义已变化，请重新观察页面"
        );
        Ok(element)
    }

    async fn element_action_snapshot(
        &mut self,
        reference_id: &str,
        for_fill: bool,
        for_scroll: bool,
    ) -> anyhow::Result<serde_json::Value> {
        let reference = self
            .element_references
            .get(reference_id)
            .cloned()
            .context("元素引用不存在或已过期，请重新观察页面")?;
        let version = self.main_frame_version().await?;
        anyhow::ensure!(
            self.active_tab_id.as_deref() == Some(reference.tab_id.as_str())
                && version.0 == reference.frame_id
                && version.1 == reference.loader_id
                && self.navigation_epoch == reference.navigation_epoch,
            "元素引用已过期：frame/document 版本已变化，请重新观察页面"
        );
        let selector = serde_json::to_string(&reference.selector)?;
        let expected_node = serde_json::to_string(&reference.node_key)?;
        let expected_role = serde_json::to_string(&reference.role)?;
        let expected_name = serde_json::to_string(&reference.name)?;
        let expected_revision = reference.page_revision;
        let action_check = if for_fill {
            "if (!info.state.editable) return { error: '目标元素不可编辑或为只读' };"
        } else if for_scroll {
            ""
        } else {
            "if (!info.clickable) return { error: '目标元素不支持结构化点击' };"
        };
        let expression = format!(
            "JSON.stringify((() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const selector = {selector}; const expectedNode = {expected_node}; const expectedRole = {expected_role}; const expectedName = {expected_name}; const expectedRevision = {expected_revision}; const nodes = api.select(selector); if (nodes.length !== 1) return {{ error: '元素引用当前未唯一命中' }}; const e = nodes[0]; const info = api.describe(e); if (info.nodeKey !== expectedNode || info.pageRevision !== expectedRevision || info.role !== expectedRole || info.name !== expectedName) return {{ error: '元素引用已失效：DOM、节点或语义已变化' }}; if (!info.state.visible) return {{ error: '目标元素不可见' }}; if (!info.state.enabled) return {{ error: '目标元素不可用或已禁用' }}; {action_check} const rect = e.getBoundingClientRect(); const left = Math.max(0, rect.left); const right = Math.min(window.innerWidth, rect.right); const top = Math.max(0, rect.top); const bottom = Math.min(window.innerHeight, rect.bottom); if (right <= left || bottom <= top) return {{ error: '目标元素位于可视区域之外' }}; const x = (left + right) / 2; const y = (top + bottom) / 2; const hit = document.elementFromPoint(x, y); if (!hit || (hit !== e && !e.contains(hit))) return {{ error: '目标元素被其他页面内容遮挡' }}; return {{ x, y, tag: info.tag, inputType: info.inputType, role: info.role, pageRevision: info.pageRevision, checked: info.state.checked, selected: info.state.selected, value: info.state.value, selectedIndex: info.state.selectedIndex, href: e instanceof HTMLAnchorElement ? e.href : '', formAction: e.form ? e.form.action : '', scrollTop: e.scrollTop, scrollLeft: e.scrollLeft, scrollHeight: e.scrollHeight, scrollWidth: e.scrollWidth, clientHeight: e.clientHeight, clientWidth: e.clientWidth }}; }})())"
        );
        let snapshot: serde_json::Value =
            serde_json::from_str(&self.eval(&expression).await?).context("无法解析元素操作状态")?;
        if let Some(error) = snapshot.get("error").and_then(serde_json::Value::as_str) {
            bail!("{error}");
        }
        Ok(snapshot)
    }

    /// Dispatch one trusted browser click at the center of the uniquely
    /// resolved visible target. This uses CDP input events rather than page JS.
    pub async fn click_element(&mut self, reference_id: &str) -> anyhow::Result<bool> {
        let target = self
            .element_action_snapshot(reference_id, false, false)
            .await?;
        for key in ["href", "formAction"] {
            if let Some(destination) = target.get(key).and_then(serde_json::Value::as_str) {
                if !destination.is_empty() {
                    self.validate_navigation_url(destination)?;
                }
            }
        }
        let x = target
            .get("x")
            .and_then(serde_json::Value::as_f64)
            .context("点击目标缺少有效 x 坐标")?;
        let y = target
            .get("y")
            .and_then(serde_json::Value::as_f64)
            .context("点击目标缺少有效 y 坐标")?;
        self.command(
            "Input.dispatchMouseEvent",
            serde_json::json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none" }),
        )
        .await?;
        self.command(
            "Input.dispatchMouseEvent",
            serde_json::json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1 }),
        )
        .await?;
        self.dispatch_mouse_release(x, y).await
    }

    async fn dispatch_mouse_release(&mut self, x: f64, y: f64) -> anyhow::Result<bool> {
        let deadline = tokio::time::Instant::now() + self.operation_timeout();
        let cdp = self.cdp.clone();
        let overflow = self.cdp.event_overflow.clone();
        let session_to_tab: HashMap<String, String> = self
            .tabs
            .values()
            .filter_map(|tab| {
                tab.session_id
                    .as_ref()
                    .map(|session_id| (session_id.clone(), tab.tab_id.clone()))
            })
            .collect();
        let mut retained = VecDeque::new();
        let mut opened_dialog = None;
        let command_result = {
            let command = self.command(
                "Input.dispatchMouseEvent",
                serde_json::json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1 }),
            );
            tokio::pin!(command);
            loop {
                tokio::select! {
                    result = &mut command => break result,
                    event = cdp.next_event() => {
                        let Some(event) = event else {
                            break Err(anyhow::anyhow!("CDP 连接已断开，点击结果未知"));
                        };
                        if let Some(dialog) = Self::take_dialog_from_event(&event, &session_to_tab) {
                            opened_dialog = Some(dialog);
                            break Ok(serde_json::Value::Null);
                        }
                        if retained.len() < MAX_CDP_EVENTS {
                            retained.push_back(event);
                        } else {
                            increment_event_overflow(&overflow);
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        break Err(anyhow::anyhow!("点击派发超过操作时限，结果未知"));
                    }
                }
            }
        };
        for event in retained {
            self.defer_event(event).await;
        }
        if let Some(dialog) = opened_dialog {
            self.pending_dialogs.insert(dialog.tab_id.clone(), dialog);
            return Ok(true);
        }
        command_result?;
        // Allow the browser event reader a short bounded window to surface a
        // dialog that raced the Input.dispatchMouseEvent response.
        self.list_dialogs(Duration::from_millis(100)).await?;
        Ok(self
            .active_tab_id
            .as_ref()
            .is_some_and(|tab_id| self.pending_dialogs.contains_key(tab_id)))
    }

    /// Select one real workspace file for a uniquely referenced native file
    /// input. The canonical path is passed to Chromium so a symlink cannot be
    /// swapped to an outside target after the boundary check.
    pub async fn upload_file(
        &mut self,
        reference_id: &str,
        supplied_path: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let reference = self
            .element_references
            .get(reference_id)
            .cloned()
            .context("upload 需要当前页面 observe/locate 返回的 ref")?;
        let workspace_root = self
            .process
            .profile
            .as_ref()
            .map(|profile| profile.workspace_root.clone())
            .context("浏览器工作区已关闭")?;
        let path = resolve_browser_upload_file(&workspace_root, supplied_path)?;
        let filename = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .context("上传文件名必须是有效 UTF-8")?
            .to_owned();
        let file_size = std::fs::metadata(&path)?.len();

        let info = self.current_reference_info(&reference).await?;
        anyhow::ensure!(
            info.get("tag").and_then(serde_json::Value::as_str) == Some("input")
                && info.get("inputType").and_then(serde_json::Value::as_str) == Some("file"),
            "upload ref 必须指向 input[type=file]"
        );
        anyhow::ensure!(
            info.pointer("/state/visible")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
                && info
                    .pointer("/state/enabled")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            "文件选择控件不可见或已禁用"
        );

        let selector = serde_json::to_string(&reference.selector)?;
        let expected_node = serde_json::to_string(&reference.node_key)?;
        let path_for_cdp = path.to_str().context("上传路径必须能表示为 UTF-8")?;
        let expression = format!(
            "(() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const nodes = api.select({selector}); if (nodes.length !== 1) throw new Error('文件选择控件当前未唯一命中'); const e = nodes[0]; const info = api.describe(e); if (info.nodeKey !== {expected_node} || info.pageRevision !== {}) throw new Error('文件选择控件引用已失效'); if (e.tagName.toLowerCase() !== 'input' || e.type !== 'file' || e.disabled || !info.state.visible) throw new Error('目标不是可用的文件选择控件'); return e; }})()",
            reference.page_revision
        );
        let remote = self
            .command(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": expression,
                    "returnByValue": false,
                    "awaitPromise": false,
                    "objectGroup": "exmachina-browser-upload",
                }),
            )
            .await?;
        if let Some(error) = remote
            .get("exceptionDetails")
            .and_then(|details| details.get("text"))
            .and_then(serde_json::Value::as_str)
        {
            bail!("上传目标已失效：{error}");
        }
        let object_id = remote
            .pointer("/result/objectId")
            .and_then(serde_json::Value::as_str)
            .context("CDP 未返回文件选择控件对象")?
            .to_owned();
        let set_files = self
            .command(
                "DOM.setFileInputFiles",
                serde_json::json!({
                    "files": [path_for_cdp],
                    "objectId": object_id,
                }),
            )
            .await;
        let _ = self
            .command(
                "Runtime.releaseObject",
                serde_json::json!({ "objectId": object_id }),
            )
            .await;
        set_files?;

        let verify_expression = format!(
            "JSON.stringify((() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const nodes = api.select({selector}); if (nodes.length !== 1) throw new Error('上传后文件选择控件不再唯一'); const e = nodes[0]; const info = api.describe(e); if (info.nodeKey !== {expected_node}) throw new Error('上传后文件选择控件引用已失效'); return Array.from(e.files || []).map(file => ({{ name: file.name, size: file.size }})); }})())"
        );
        let uploaded: Vec<serde_json::Value> =
            serde_json::from_str(&self.eval(&verify_expression).await?)
                .context("无法回读浏览器文件选择结果")?;
        anyhow::ensure!(uploaded.len() == 1, "浏览器未选择且仅选择请求的一个文件");
        anyhow::ensure!(
            uploaded[0].get("name").and_then(serde_json::Value::as_str) == Some(filename.as_str())
                && uploaded[0].get("size").and_then(serde_json::Value::as_u64) == Some(file_size),
            "浏览器实际选择的文件名或大小与请求不一致"
        );
        Ok(serde_json::json!({
            "uploaded": true,
            "fileName": filename,
            "bytes": file_size,
            "tabId": reference.tab_id,
        }))
    }

    /// Replace the contents of an editable element using native keyboard/text
    /// input. Focus is released at the end so the browser emits its normal
    /// change event; no page-authored value assignment is used.
    pub async fn fill_element(&mut self, reference_id: &str, value: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            value.chars().count() <= MAX_BROWSER_FILL_CHARS,
            "填入文本超过 {MAX_BROWSER_FILL_CHARS} 字符上限"
        );
        let target = self
            .element_action_snapshot(reference_id, true, false)
            .await?;
        anyhow::ensure!(
            !matches!(
                target.get("inputType").and_then(serde_json::Value::as_str),
                Some("file")
            ),
            "文件选择控件必须使用受限上传操作"
        );
        let reference = self
            .element_references
            .get(reference_id)
            .cloned()
            .context("元素引用已失效，请重新观察页面")?;
        let selector = serde_json::to_string(&reference.selector)?;
        let expected_node = serde_json::to_string(&reference.node_key)?;
        let expected_revision = reference.page_revision;
        let focus_expression = format!(
            "(() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const selector = {selector}; const nodes = api.select(selector); if (nodes.length !== 1) throw new Error('元素引用当前未唯一命中'); const e = nodes[0]; const info = api.describe(e); if (info.nodeKey !== {expected_node} || info.pageRevision !== {expected_revision}) throw new Error('元素引用已失效'); if (!info.state.visible || !info.state.enabled || !info.state.editable) throw new Error('目标元素不可见、不可用或不可编辑'); e.focus(); if (document.activeElement !== e) throw new Error('目标元素无法获得焦点，未发送输入'); return true; }})()"
        );
        self.eval(&focus_expression).await?;

        for (payload, key, code, virtual_key, modifiers) in [
            ("keyDown", "Control", "ControlLeft", 17, 2),
            ("keyDown", "a", "KeyA", 65, 2),
            ("keyUp", "a", "KeyA", 65, 2),
            ("keyUp", "Control", "ControlLeft", 17, 0),
            ("keyDown", "Backspace", "Backspace", 8, 0),
            ("keyUp", "Backspace", "Backspace", 8, 0),
        ] {
            self.command(
                "Input.dispatchKeyEvent",
                serde_json::json!({
                    "type": payload,
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": virtual_key,
                    "nativeVirtualKeyCode": virtual_key,
                    "modifiers": modifiers,
                }),
            )
            .await?;
        }
        self.command("Input.insertText", serde_json::json!({ "text": value }))
            .await?;

        let expected_value = serde_json::to_string(value)?;
        let verify_expression = format!(
            "JSON.stringify((() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const nodes = api.select({selector}); if (nodes.length !== 1) return {{ error: '填入后元素引用不再唯一' }}; const e = nodes[0]; const info = api.describe(e); if (info.nodeKey !== {expected_node}) return {{ error: '填入后目标节点已变化' }}; e.blur(); const actual = ('value' in e) ? e.value : e.innerText; return {{ matches: actual === {expected_value}, length: Array.from(actual || '').length }}; }})())"
        );
        let result: serde_json::Value = serde_json::from_str(&self.eval(&verify_expression).await?)
            .context("无法验证填入结果")?;
        if let Some(error) = result.get("error").and_then(serde_json::Value::as_str) {
            bail!("{error}");
        }
        anyhow::ensure!(
            result
                .get("matches")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            "填入未生效：回读值与请求不一致"
        );
        Ok(())
    }

    async fn current_reference_info(
        &mut self,
        reference: &BrowserElementReference,
    ) -> anyhow::Result<serde_json::Value> {
        let version = self.main_frame_version().await?;
        anyhow::ensure!(
            self.active_tab_id.as_deref() == Some(reference.tab_id.as_str())
                && version.0 == reference.frame_id
                && version.1 == reference.loader_id
                && self.navigation_epoch == reference.navigation_epoch,
            "元素引用已过期：frame/document 版本已变化，请重新观察页面"
        );
        let selector = serde_json::to_string(&reference.selector)?;
        let expected_node = serde_json::to_string(&reference.node_key)?;
        let expression = format!(
            "JSON.stringify((() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const nodes = api.select({selector}); if (nodes.length !== 1) return {{ error: '元素引用当前未唯一命中' }}; const info = api.describe(nodes[0]); if (info.nodeKey !== {expected_node}) return {{ error: '元素引用已失效：目标节点已变化' }}; return info; }})())"
        );
        let info: serde_json::Value =
            serde_json::from_str(&self.eval(&expression).await?).context("无法读取元素当前状态")?;
        if let Some(error) = info.get("error").and_then(serde_json::Value::as_str) {
            bail!("{error}");
        }
        Ok(info)
    }

    async fn focus_reference(&mut self, reference: &BrowserElementReference) -> anyhow::Result<()> {
        let selector = serde_json::to_string(&reference.selector)?;
        let expected_node = serde_json::to_string(&reference.node_key)?;
        let expected_revision = reference.page_revision;
        let expression = format!(
            "(() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const nodes = api.select({selector}); if (nodes.length !== 1) throw new Error('元素引用当前未唯一命中'); const e = nodes[0]; const info = api.describe(e); if (info.nodeKey !== {expected_node} || info.pageRevision !== {expected_revision}) throw new Error('元素引用已失效'); if (!info.state.visible || !info.state.enabled) throw new Error('目标元素不可见或不可用'); e.focus(); if (document.activeElement !== e) throw new Error('目标元素无法获得焦点'); return true; }})()"
        );
        self.eval(&expression).await?;
        Ok(())
    }

    async fn dispatch_key_spec(
        &mut self,
        spec: &BrowserKeySpec,
        modifiers: &[BrowserKeySpec],
        modifier_mask: i64,
    ) -> anyhow::Result<()> {
        for modifier in modifiers {
            self.command(
                "Input.dispatchKeyEvent",
                serde_json::json!({
                    "type": "keyDown",
                    "key": modifier.key,
                    "code": modifier.code,
                    "windowsVirtualKeyCode": modifier.virtual_key_code,
                    "nativeVirtualKeyCode": modifier.virtual_key_code,
                    "modifiers": modifier_mask,
                }),
            )
            .await?;
        }

        let mut key_down = serde_json::json!({
            "type": "keyDown",
            "key": spec.key,
            "code": spec.code,
            "windowsVirtualKeyCode": spec.virtual_key_code,
            "nativeVirtualKeyCode": spec.virtual_key_code,
            "modifiers": modifier_mask,
        });
        if modifier_mask == 0 {
            if let Some(text) = &spec.text {
                key_down["text"] = serde_json::Value::String(text.clone());
                key_down["unmodifiedText"] = serde_json::Value::String(text.clone());
            } else if spec.key == "Enter" {
                key_down["text"] = serde_json::Value::String("\r".to_owned());
                key_down["unmodifiedText"] = serde_json::Value::String("\r".to_owned());
            }
        }
        self.command("Input.dispatchKeyEvent", key_down).await?;
        self.command(
            "Input.dispatchKeyEvent",
            serde_json::json!({
                "type": "keyUp",
                "key": spec.key,
                "code": spec.code,
                "windowsVirtualKeyCode": spec.virtual_key_code,
                "nativeVirtualKeyCode": spec.virtual_key_code,
                "modifiers": modifier_mask,
            }),
        )
        .await?;

        for modifier in modifiers.iter().rev() {
            self.command(
                "Input.dispatchKeyEvent",
                serde_json::json!({
                    "type": "keyUp",
                    "key": modifier.key,
                    "code": modifier.code,
                    "windowsVirtualKeyCode": modifier.virtual_key_code,
                    "nativeVirtualKeyCode": modifier.virtual_key_code,
                    "modifiers": 0,
                }),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn select_element(
        &mut self,
        reference_id: &str,
        option: Option<&str>,
        option_index: Option<usize>,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::ensure!(
            option.is_some() ^ option_index.is_some(),
            "select 必须提供唯一的 option/value 或 optionIndex"
        );
        let target = self
            .element_action_snapshot(reference_id, false, false)
            .await?;
        anyhow::ensure!(
            target.get("tag").and_then(serde_json::Value::as_str) == Some("select"),
            "select 只支持原生 select 元素"
        );
        let reference = self
            .element_references
            .get(reference_id)
            .cloned()
            .context("元素引用已失效，请重新观察页面")?;
        let selector = serde_json::to_string(&reference.selector)?;
        let requested = serde_json::to_string(&option)?;
        let requested_index = option_index
            .map(|value| serde_json::json!(value))
            .unwrap_or(serde_json::Value::Null);
        let expression = format!(
            "JSON.stringify((() => {{ const api = {INTERACTIVE_ELEMENTS_JS}; const nodes = api.select({selector}); if (nodes.length !== 1) return {{ error: '元素引用当前未唯一命中' }}; const e = nodes[0]; const info = api.describe(e); if (info.nodeKey !== {expected_node} || info.pageRevision !== {expected_revision}) return {{ error: '元素引用已失效' }}; if (e.multiple) return {{ error: '暂不支持 multiple select' }}; const options = Array.from(e.options); const requested = {requested}; const requestedIndex = {requested_index}; const matches = options.map((item, index) => ({{ item, index }})).filter(pair => requestedIndex !== null ? pair.index === requestedIndex : (pair.item.value === requested || pair.item.label.trim() === requested || (pair.item.textContent || '').trim() === requested)); if (matches.length !== 1) return {{ error: matches.length === 0 ? 'select 选项未命中' : 'select 选项不唯一' }}; const pair = matches[0]; if (pair.item.disabled || pair.item.parentElement?.disabled) return {{ error: 'select 选项不可用' }}; return {{ index: pair.index, currentIndex: e.selectedIndex }}; }})())",
            expected_node = serde_json::to_string(&reference.node_key)?,
            expected_revision = reference.page_revision,
        );
        let selected: serde_json::Value =
            serde_json::from_str(&self.eval(&expression).await?).context("无法解析 select 选项")?;
        if let Some(error) = selected.get("error").and_then(serde_json::Value::as_str) {
            bail!("{error}");
        }
        let index = selected
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .context("select 结果缺少选项索引")? as usize;
        anyhow::ensure!(
            index <= 512,
            "select 选项距离起点过远，拒绝发送过多键盘事件"
        );
        self.focus_reference(&reference).await?;
        self.dispatch_key_spec(&browser_key_spec("Home")?, &[], 0)
            .await?;
        let down = browser_key_spec("ArrowDown")?;
        for _ in 0..index {
            self.dispatch_key_spec(&down, &[], 0).await?;
        }
        self.dispatch_key_spec(&browser_key_spec("Enter")?, &[], 0)
            .await?;
        let info = self.current_reference_info(&reference).await?;
        let actual_index = info
            .pointer("/state/selectedIndex")
            .and_then(serde_json::Value::as_u64)
            .context("无法回读 select 选项索引")? as usize;
        anyhow::ensure!(
            actual_index == index,
            "select 未生效：期望索引 {index}，实际索引 {actual_index}"
        );
        Ok(serde_json::json!({
            "selectedIndex": actual_index,
            "value": info.pointer("/state/value").cloned().unwrap_or(serde_json::Value::Null),
            "selected": info.pointer("/state/selected").cloned().unwrap_or(serde_json::Value::Null),
        }))
    }

    pub async fn set_checked_element(
        &mut self,
        reference_id: &str,
        checked: bool,
    ) -> anyhow::Result<serde_json::Value> {
        let target = self
            .element_action_snapshot(reference_id, false, false)
            .await?;
        let role = target.get("role").and_then(serde_json::Value::as_str);
        anyhow::ensure!(
            matches!(role, Some("checkbox") | Some("switch")),
            "check 只支持 checkbox 或 switch 元素"
        );
        let current = target
            .get("checked")
            .and_then(serde_json::Value::as_bool)
            .context("目标元素没有可读的 checked 状态")?;
        let reference = self
            .element_references
            .get(reference_id)
            .cloned()
            .context("元素引用已失效，请重新观察页面")?;
        if current != checked {
            anyhow::ensure!(
                !self.click_element(reference_id).await?,
                "勾选操作触发了网页对话框，请先显式处理对话框"
            );
        }
        let info = self.current_reference_info(&reference).await?;
        let actual = info
            .pointer("/state/checked")
            .and_then(serde_json::Value::as_bool)
            .context("无法回读 checked 状态")?;
        anyhow::ensure!(
            actual == checked,
            "check 未生效：期望 {checked}，实际 {actual}"
        );
        Ok(serde_json::json!({ "checked": actual }))
    }

    pub async fn key_element(
        &mut self,
        reference_id: &str,
        key_input: &str,
        modifiers: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let target = self
            .element_action_snapshot(reference_id, false, false)
            .await?;
        let reference = self
            .element_references
            .get(reference_id)
            .cloned()
            .context("元素引用已失效，请重新观察页面")?;
        let mut parts: Vec<&str> = key_input
            .split('+')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        let key_name = parts.pop().context("key 不能为空")?;
        let mut modifier_text = parts.join("+");
        if !modifiers.trim().is_empty() {
            if !modifier_text.is_empty() {
                modifier_text.push('+');
            }
            modifier_text.push_str(modifiers.trim());
        }
        let (modifier_specs, modifier_mask) = browser_modifier_specs(&modifier_text)?;
        let spec = browser_key_spec(key_name)?;
        self.focus_reference(&reference).await?;
        self.dispatch_key_spec(&spec, &modifier_specs, modifier_mask)
            .await?;
        let selector = serde_json::to_string(&reference.selector)?;
        let focused_after = self
            .eval(&format!(
                "String((() => {{ const e = document.querySelector({selector}); return !!e && document.activeElement === e; }})())"
            ))
            .await
            .unwrap_or_else(|_| "false".to_owned());
        let info = self.current_reference_info(&reference).await.ok();
        Ok(serde_json::json!({
            "key": spec.key,
            "modifiers": modifier_text,
            "focusedBefore": true,
            "focusedAfter": focused_after == "true",
            "value": info.as_ref().and_then(|value| value.pointer("/state/value")).cloned().unwrap_or(serde_json::Value::Null),
            "targetRole": target.get("role").cloned().unwrap_or(serde_json::Value::Null),
        }))
    }

    pub async fn scroll_element(
        &mut self,
        reference_id: Option<&str>,
        delta_x: i64,
        delta_y: i64,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::ensure!(delta_x != 0 || delta_y != 0, "scroll 至少需要非零 dx 或 dy");
        anyhow::ensure!(
            delta_x.unsigned_abs() <= MAX_BROWSER_SCROLL_DELTA as u64
                && delta_y.unsigned_abs() <= MAX_BROWSER_SCROLL_DELTA as u64,
            "scroll delta 超过 {MAX_BROWSER_SCROLL_DELTA} 上限"
        );
        if let Some(reference_id) = reference_id {
            let target = self
                .element_action_snapshot(reference_id, false, true)
                .await?;
            let can_x = target
                .get("scrollWidth")
                .and_then(serde_json::Value::as_f64)
                .zip(
                    target
                        .get("clientWidth")
                        .and_then(serde_json::Value::as_f64),
                )
                .is_some_and(|(width, client)| width > client + 1.0);
            let can_y = target
                .get("scrollHeight")
                .and_then(serde_json::Value::as_f64)
                .zip(
                    target
                        .get("clientHeight")
                        .and_then(serde_json::Value::as_f64),
                )
                .is_some_and(|(height, client)| height > client + 1.0);
            anyhow::ensure!(
                (delta_x == 0 || can_x) && (delta_y == 0 || can_y),
                "目标元素在请求方向不可滚动"
            );
            let x = target
                .get("x")
                .and_then(serde_json::Value::as_f64)
                .context("滚动目标缺少 x 坐标")?;
            let y = target
                .get("y")
                .and_then(serde_json::Value::as_f64)
                .context("滚动目标缺少 y 坐标")?;
            let reference = self
                .element_references
                .get(reference_id)
                .cloned()
                .context("元素引用已失效，请重新观察页面")?;
            let before_x = target
                .get("scrollLeft")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            let before_y = target
                .get("scrollTop")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            let scroll_width = target
                .get("scrollWidth")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            let scroll_height = target
                .get("scrollHeight")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            let client_width = target
                .get("clientWidth")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            let client_height = target
                .get("clientHeight")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            self.command(
                "Input.dispatchMouseEvent",
                serde_json::json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none", "buttons": 0, "pointerType": "mouse" }),
            )
            .await?;
            self.command(
                "Input.dispatchMouseEvent",
                serde_json::json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": delta_x, "deltaY": delta_y, "buttons": 0, "pointerType": "mouse" }),
            )
            .await?;
            let mut after = self.current_reference_info(&reference).await?;
            // Wheel delivery is asynchronous. Observe the real element before
            // issuing a fallback so a delayed first input is not duplicated.
            for _ in 0..20 {
                let moved = |key, before, delta| {
                    delta == 0
                        || after
                            .pointer(key)
                            .and_then(serde_json::Value::as_f64)
                            .is_some_and(|position| (position - before) * delta as f64 > 0.0)
                };
                if moved("/state/scrollLeft", before_x, delta_x)
                    && moved("/state/scrollTop", before_y, delta_y)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                after = self.current_reference_info(&reference).await?;
            }
            let mut after_x = after
                .pointer("/state/scrollLeft")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            let mut after_y = after
                .pointer("/state/scrollTop")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            if (delta_x != 0 && (after_x - before_x).abs() == 0.0)
                || (delta_y != 0 && (after_y - before_y).abs() == 0.0)
            {
                self.command(
                    "Input.synthesizeScrollGesture",
                    serde_json::json!({
                        "x": x,
                        "y": y,
                        "xDistance": if after_x == before_x { -delta_x } else { 0 },
                        "yDistance": if after_y == before_y { -delta_y } else { 0 },
                        "speed": 800,
                        "gestureSourceType": "default"
                    }),
                )
                .await?;
                tokio::time::sleep(Duration::from_millis(100)).await;
                after = self.current_reference_info(&reference).await?;
                after_x = after
                    .pointer("/state/scrollLeft")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0);
                after_y = after
                    .pointer("/state/scrollTop")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0);
            }
            anyhow::ensure!(
                (delta_x == 0 || (after_x - before_x) * delta_x as f64 > 0.0)
                    && (delta_y == 0 || (after_y - before_y) * delta_y as f64 > 0.0),
                "滚动未改变目标元素位置，可能已到达边界（before=({before_x},{before_y}), after=({after_x},{after_y}), requested=({delta_x},{delta_y}), point=({x},{y}), size=({scroll_width},{scroll_height}), client=({client_width},{client_height})）"
            );
            return Ok(serde_json::json!({ "scrollLeft": after_x, "scrollTop": after_y }));
        }

        let before: serde_json::Value = serde_json::from_str(
            &self
                .eval("JSON.stringify({x: window.scrollX, y: window.scrollY, width: window.innerWidth, height: window.innerHeight})")
                .await?,
        )?;
        let x = before
            .get("width")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(800.0)
            / 2.0;
        let y = before
            .get("height")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(600.0)
            / 2.0;
        self.command(
            "Input.dispatchMouseEvent",
            serde_json::json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none", "buttons": 0, "pointerType": "mouse" }),
        )
        .await?;
        self.command(
            "Input.dispatchMouseEvent",
            serde_json::json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": delta_x, "deltaY": delta_y, "buttons": 0, "pointerType": "mouse" }),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut after: serde_json::Value = serde_json::from_str(
            &self
                .eval("JSON.stringify({x: window.scrollX, y: window.scrollY})")
                .await?,
        )?;
        let moved_x = (after
            .get("x")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0)
            - before
                .get("x")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0))
        .abs()
            > 0.0;
        let moved_y = (after
            .get("y")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0)
            - before
                .get("y")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0))
        .abs()
            > 0.0;
        if (delta_x != 0 && !moved_x) || (delta_y != 0 && !moved_y) {
            self.command(
                "Input.synthesizeScrollGesture",
                serde_json::json!({
                    "x": x,
                    "y": y,
                    "xDistance": if moved_x { 0 } else { -delta_x },
                    "yDistance": if moved_y { 0 } else { -delta_y },
                    "speed": 800,
                    "gestureSourceType": "default"
                }),
            )
            .await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
            after = serde_json::from_str(
                &self
                    .eval("JSON.stringify({x: window.scrollX, y: window.scrollY})")
                    .await?,
            )?;
        }
        let moved_x = (after
            .get("x")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0)
            - before
                .get("x")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0))
        .abs()
            > 0.0;
        let moved_y = (after
            .get("y")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0)
            - before
                .get("y")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0))
        .abs()
            > 0.0;
        anyhow::ensure!(
            (delta_x == 0 || moved_x) && (delta_y == 0 || moved_y),
            "页面滚动未改变位置，可能已到达边界"
        );
        Ok(after)
    }

    /// Navigate and return the final URL only after this navigation's loader
    /// reaches its load lifecycle event. A previous document is never accepted
    /// as the result merely because it was already complete.
    pub async fn navigate(&mut self, url: &str) -> anyhow::Result<String> {
        self.validate_navigation_url(url.trim())?;
        self.navigation_epoch = self.navigation_epoch.saturating_add(1);
        if self.element_references.len() > MAX_ELEMENT_REFERENCES / 2 {
            self.element_references.clear();
        }
        let deadline = tokio::time::Instant::now() + self.operation_timeout();
        let response = tokio::time::timeout_at(
            deadline,
            self.command("Page.navigate", serde_json::json!({ "url": url })),
        )
        .await
        .context("导航命令等待超时")??;
        if let Some(error) = response
            .get("errorText")
            .and_then(serde_json::Value::as_str)
            .filter(|error| !error.is_empty())
        {
            bail!("页面导航失败：{error}");
        }
        if response
            .get("isDownload")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            bail!("导航触发了文件下载，未产生可观察页面");
        }
        let frame_id = response
            .get("frameId")
            .and_then(serde_json::Value::as_str)
            .context("导航响应缺少 frameId，无法确认目标页面")?
            .to_owned();
        if let Some(loader_id) = response.get("loaderId").and_then(serde_json::Value::as_str) {
            self.wait_for_navigation_load(&frame_id, loader_id, deadline)
                .await?;
        } else {
            // Same-document navigations (e.g. fragment changes) have no loader.
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            self.wait_for_url(url, remaining).await?;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        self.wait_for_ready_state("complete", remaining).await?;
        self.current_url().await
    }

    fn operation_timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs).min(MAX_BROWSER_WAIT)
    }

    async fn wait_for_navigation_load(
        &mut self,
        frame_id: &str,
        loader_id: &str,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        let session_id = self
            .session_id
            .as_deref()
            .context("页面 CDP session 未建立")?
            .to_owned();
        let mut deferred = std::mem::take(&mut *self.deferred_events.lock().await);
        let mut retained = VecDeque::new();
        let mut found_load = false;
        while let Some(event) = deferred.pop_front() {
            if is_navigation_load(&event, &session_id, frame_id, loader_id) {
                found_load = true;
                break;
            }
            retained.push_back(event);
        }
        let result = if found_load {
            Ok(())
        } else {
            loop {
                let event = match tokio::time::timeout_at(deadline, self.cdp.next_event()).await {
                    Ok(Some(event)) => event,
                    Ok(None) => break Err(anyhow::anyhow!("CDP 连接已断开，导航未完成")),
                    Err(_) => break Err(anyhow::anyhow!("等待本次导航加载事件超时")),
                };
                if is_navigation_load(&event, &session_id, frame_id, loader_id) {
                    break Ok(());
                }
                if retained.len() < MAX_CDP_EVENTS {
                    retained.push_back(event);
                } else {
                    increment_event_overflow(&self.cdp.event_overflow);
                }
            }
        };
        let mut deferred_events = self.deferred_events.lock().await;
        let previously_deferred = std::mem::take(&mut *deferred_events);
        let mut bounded = VecDeque::with_capacity(MAX_CDP_EVENTS);
        for event in retained
            .into_iter()
            .chain(deferred)
            .chain(previously_deferred)
        {
            if bounded.len() < MAX_CDP_EVENTS {
                bounded.push_back(event);
            } else {
                increment_event_overflow(&self.cdp.event_overflow);
            }
        }
        *deferred_events = bounded;
        result
    }

    fn bounded_wait(&self, requested: Duration) -> Duration {
        requested
            .min(self.operation_timeout())
            .min(MAX_BROWSER_WAIT)
    }

    pub async fn current_url(&mut self) -> anyhow::Result<String> {
        self.eval("location.href").await
    }

    pub async fn wait_for_url(
        &mut self,
        expected: &str,
        timeout: Duration,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(!expected.is_empty(), "等待 URL 需要非空 expectedUrl");
        let deadline = tokio::time::Instant::now() + self.bounded_wait(timeout);
        loop {
            let actual = tokio::time::timeout_at(deadline, self.current_url())
                .await
                .context("等待 URL 超时")??;
            if actual == expected {
                return Ok(actual);
            }
            sleep_until_next_poll(deadline).await?;
        }
    }

    pub async fn wait_for_ready_state(
        &mut self,
        expected: &str,
        timeout: Duration,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(
            matches!(expected, "loading" | "interactive" | "complete"),
            "readyState 仅支持 loading / interactive / complete"
        );
        let deadline = tokio::time::Instant::now() + self.bounded_wait(timeout);
        loop {
            let state = tokio::time::timeout_at(deadline, self.eval("document.readyState"))
                .await
                .context("等待 readyState 超时")??;
            let rank = |value| match value {
                "loading" => Some(0),
                "interactive" => Some(1),
                "complete" => Some(2),
                _ => None,
            };
            let reached = rank(&state)
                .zip(rank(expected))
                .is_some_and(|(actual, target)| actual >= target);
            if reached {
                return Ok(state);
            }
            sleep_until_next_poll(deadline).await?;
        }
    }

    pub async fn wait_for_selector(
        &mut self,
        selector: &str,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!selector.is_empty(), "等待元素需要非空 selector");
        let encoded = serde_json::to_string(selector)?;
        let expression = format!("document.querySelector({encoded}) !== null");
        let deadline = tokio::time::Instant::now() + self.bounded_wait(timeout);
        loop {
            let found = tokio::time::timeout_at(deadline, self.eval(&expression))
                .await
                .context("等待元素超时")??;
            if found == "true" {
                return Ok(());
            }
            sleep_until_next_poll(deadline).await?;
        }
    }

    /// 执行 JS：**表达式或 IIFE**（返回其求值结果，序列化为字符串）。
    /// 注意：多语句脚本请自行包成 `(function(){ … return x; })()` —— 我们不做隐式包装，
    /// 否则「表达式本身是 IIFE」的常见写法会被再包一层而丢掉返回值。
    pub async fn eval(&mut self, expr: &str) -> anyhow::Result<String> {
        let r = self
            .command(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": expr,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(exc) = r.pointer("/exceptionDetails") {
            bail!(
                "页面脚本异常：{}",
                exc.get("text").and_then(|t| t.as_str()).unwrap_or("未知")
            );
        }
        Ok(match r.pointer("/result/value") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        })
    }

    /// 当前页标题 + 正文（JS innerText，渲染后的真实文本）
    pub async fn page_text(&mut self, max_chars: usize) -> anyhow::Result<(String, String)> {
        let title = self.eval("document.title").await.unwrap_or_default();
        let text = self
            .eval(
                "(function(){ var b = document.body; if(!b) return ''; \
                 var t = b.innerText || ''; return t.replace(/\\n{3,}/g,'\\n\\n'); })()",
            )
            .await?;
        let trimmed: String = text.trim().chars().take(max_chars).collect();
        Ok((title, trimmed))
    }

    /// 截图落盘：返回工作区相对路径
    pub async fn screenshot(
        &mut self,
        workspace_root: &Path,
        name: &str,
    ) -> anyhow::Result<String> {
        let r = self
            .command(
                "Page.captureScreenshot",
                serde_json::json!({ "format": "png" }),
            )
            .await?;
        let b64 = r
            .get("data")
            .and_then(|d| d.as_str())
            .context("截图数据缺失")?;
        let bytes = b64_decode(b64).context("截图 base64 解码失败")?;
        let dir = workspace_root.join(".exmachina").join("screenshots");
        std::fs::create_dir_all(&dir)?;
        let stem: String = if name.trim().is_empty() {
            crate::types::now_iso().replace([':', '-'], "")
        } else {
            name.trim()
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
                .collect()
        };
        let file = dir.join(format!("{stem}.png"));
        std::fs::write(&file, bytes)?;
        Ok(file
            .strip_prefix(workspace_root)
            .map(|p| p.display().to_string().replace('\\', "/"))
            .unwrap_or_else(|_| file.display().to_string()))
    }

    /// 关闭浏览器进程（并清理临时 profile）
    pub fn shutdown(&mut self) -> anyhow::Result<()> {
        self.cdp.close();
        self.process.cleanup();
        if let Some(error) = self.process.cleanup_error() {
            bail!("{error}");
        }
        Ok(())
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

impl Drop for CdpDispatcher {
    fn drop(&mut self) {
        self.close();
    }
}

/// Hard upper bound for independent browser processes/profiles owned by one gateway.
pub(crate) const MAX_BROWSER_SESSIONS: usize = 4;

pub(crate) struct BrowserSessionEntry {
    pub(crate) close_requested: std::sync::atomic::AtomicBool,
    pub(crate) stop_requested: std::sync::atomic::AtomicBool,
    pub(crate) needs_observation: std::sync::atomic::AtomicBool,
    close_failed: std::sync::atomic::AtomicBool,
    active_calls: std::sync::atomic::AtomicUsize,
    dispatcher: parking_lot::Mutex<Option<std::sync::Weak<CdpDispatcher>>>,
    pub(crate) session: tokio::sync::Mutex<Option<BrowserSession>>,
}

impl BrowserSessionEntry {
    fn new() -> Self {
        Self {
            close_requested: std::sync::atomic::AtomicBool::new(false),
            stop_requested: std::sync::atomic::AtomicBool::new(false),
            needs_observation: std::sync::atomic::AtomicBool::new(false),
            close_failed: std::sync::atomic::AtomicBool::new(false),
            active_calls: std::sync::atomic::AtomicUsize::new(0),
            dispatcher: parking_lot::Mutex::new(None),
            session: tokio::sync::Mutex::new(None),
        }
    }

    pub(crate) fn bind_dispatcher(&self, session: &BrowserSession) {
        *self.dispatcher.lock() = Some(Arc::downgrade(&session.cdp));
    }

    pub(crate) fn clear_dispatcher(&self) {
        *self.dispatcher.lock() = None;
    }

    pub(crate) fn discard_disconnected(
        &self,
        session: &mut Option<BrowserSession>,
    ) -> anyhow::Result<bool> {
        if !session
            .as_ref()
            .is_some_and(BrowserSession::is_disconnected)
        {
            return Ok(false);
        }
        if let Some(mut previous) = session.take() {
            if let Err(error) = previous.shutdown() {
                *session = Some(previous);
                return Err(error);
            }
        }
        self.needs_observation.store(true, Ordering::Release);
        self.clear_dispatcher();
        Ok(true)
    }
}

/// Browser processes and profiles are keyed by the actual task session, not by
/// workspace. Separate sessions in one project must not share login state.
pub(crate) struct BrowserSessions {
    entries: parking_lot::Mutex<HashMap<String, Arc<BrowserSessionEntry>>>,
}

impl BrowserSessions {
    pub(crate) fn new() -> Self {
        Self {
            entries: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn get_or_create(
        self: &Arc<Self>,
        session_id: &str,
    ) -> anyhow::Result<(Arc<BrowserSessionEntry>, BrowserSessionCallGuard)> {
        let mut entries = self.entries.lock();
        let entry = if let Some(entry) = entries.get(session_id) {
            anyhow::ensure!(
                !entry.close_requested.load(Ordering::Acquire)
                    && !entry.stop_requested.load(Ordering::Acquire),
                "浏览器会话正在停止或关闭"
            );
            entry.clone()
        } else {
            anyhow::ensure!(
                entries.len() < MAX_BROWSER_SESSIONS,
                "浏览器会话已达到资源上限（{MAX_BROWSER_SESSIONS}）"
            );
            let entry = Arc::new(BrowserSessionEntry::new());
            entries.insert(session_id.to_owned(), entry.clone());
            entry
        };
        entry.active_calls.fetch_add(1, Ordering::AcqRel);
        Ok((
            entry.clone(),
            BrowserSessionCallGuard {
                manager: self.clone(),
                session_id: session_id.to_owned(),
                entry,
            },
        ))
    }

    fn remove_entry(&self, session_id: &str, expected: &Arc<BrowserSessionEntry>) {
        let mut entries = self.entries.lock();
        let matches = entries
            .get(session_id)
            .is_some_and(|entry| Arc::ptr_eq(entry, expected));
        if matches {
            entries.remove(session_id);
        }
    }

    fn finish_call(&self, session_id: &str, entry: &Arc<BrowserSessionEntry>) {
        if entry.active_calls.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        if !entry.close_requested.load(Ordering::Acquire)
            && !entry.stop_requested.load(Ordering::Acquire)
        {
            let Ok(session) = entry.session.try_lock() else {
                return;
            };
            let empty = session.is_none();
            drop(session);
            if empty && !entry.needs_observation.load(Ordering::Acquire) {
                // Failed startup left an empty reservation; release its capacity.
                self.remove_entry(session_id, entry);
            }
            return;
        }
        if entry.close_failed.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut session) = entry.session.try_lock() else {
            return;
        };
        if let Some(mut session) = session.take() {
            if session.shutdown().is_err() {
                entry.close_failed.store(true, Ordering::Release);
                return;
            }
        }
        let retain_for_observation = entry.needs_observation.load(Ordering::Acquire)
            && !entry.close_requested.load(Ordering::Acquire);
        drop(session);
        if !retain_for_observation {
            self.remove_entry(session_id, entry);
        }
    }

    #[cfg(test)]
    #[cfg(unix)]
    fn len(&self) -> usize {
        self.entries.lock().len()
    }

    /// Windows 上先让空闲的 Chromium 提交并关闭自己的文件。无论 CDP 是否
    /// 应答，子任务的 finish/Drop 仍负责强制终止、核对作业和清理独占目录。
    #[cfg(windows)]
    pub(crate) async fn prepare_child_close(&self, session_id: &str) {
        let Some(entry) = self.entries.lock().get(session_id).cloned() else {
            return;
        };
        let Ok(mut guard) = entry.session.try_lock() else {
            return;
        };
        let Some(session) = guard.as_mut() else {
            return;
        };
        if entry.active_calls.load(Ordering::Acquire) != 0 || session.is_disconnected() {
            return;
        }
        entry.close_requested.store(true, Ordering::Release);
        let grace = Duration::from_secs(2);
        let _ = tokio::time::timeout(grace, async {
            let _ = session
                .cdp
                .command("Browser.close", serde_json::json!({}), None, grace)
                .await;
            while matches!(
                session.process.child.as_mut().map(Child::try_wait),
                Some(Ok(None))
            ) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }

    /// Synchronous lifecycle hook used by Core::delete_session. An in-flight
    /// operation observes the close flag and performs cleanup when it releases
    /// its session lock; an idle process is stopped immediately.
    pub(crate) fn close_now(&self, session_id: &str) -> anyhow::Result<()> {
        let entry = {
            let entries = self.entries.lock();
            let entry = entries.get(session_id).cloned();
            if let Some(entry) = &entry {
                entry.close_requested.store(true, Ordering::Release);
            }
            entry
        };
        let Some(entry) = entry else {
            return Ok(());
        };
        if let Some(cdp) = entry
            .dispatcher
            .lock()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            cdp.close();
        }
        if let Ok(mut session) = entry.session.try_lock() {
            if let Some(mut session) = session.take() {
                if let Err(error) = session.shutdown() {
                    entry.close_failed.store(true, Ordering::Release);
                    return Err(error);
                }
            }
            drop(session);
            self.remove_entry(session_id, &entry);
        }
        Ok(())
    }

    /// Interrupts CDP waiters without waiting for the serialized tool call. The
    /// last active call owns process/profile cleanup; an idle browser is cleaned
    /// up here immediately.
    pub(crate) async fn stop(&self, session_id: &str) -> anyhow::Result<bool> {
        let entry = self.entries.lock().get(session_id).cloned();
        let Some(entry) = entry else {
            return Ok(false);
        };
        entry.needs_observation.store(true, Ordering::Release);
        entry.stop_requested.store(true, Ordering::Release);
        if let Some(cdp) = entry
            .dispatcher
            .lock()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            cdp.close();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while entry.active_calls.load(Ordering::Acquire) != 0 {
            if tokio::time::Instant::now() >= deadline {
                bail!("已发出停止请求，但活动浏览器调用未在 5 秒内收敛");
            }
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(10)),
            )
            .await;
        }
        let mut session = tokio::time::timeout_at(deadline, entry.session.lock())
            .await
            .context("停止后回收浏览器会话超过 5 秒")?;
        if let Some(mut session) = session.take() {
            if let Err(error) = session.shutdown() {
                entry.close_failed.store(true, Ordering::Release);
                return Err(error);
            }
        }
        drop(session);
        if entry.close_requested.load(Ordering::Acquire) {
            self.remove_entry(session_id, &entry);
        } else {
            entry.stop_requested.store(false, Ordering::Release);
            entry.clear_dispatcher();
        }
        Ok(true)
    }

    pub(crate) async fn close(&self, session_id: &str) -> anyhow::Result<bool> {
        let entry = {
            let entries = self.entries.lock();
            let entry = entries.get(session_id).cloned();
            if let Some(entry) = &entry {
                entry.close_requested.store(true, Ordering::Release);
            }
            entry
        };
        let Some(entry) = entry else {
            return Ok(false);
        };
        if let Some(cdp) = entry
            .dispatcher
            .lock()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            cdp.close();
        }
        let mut session = entry.session.lock().await;
        if let Some(mut session) = session.take() {
            if let Err(error) = session.shutdown() {
                entry.close_failed.store(true, Ordering::Release);
                return Err(error);
            }
        }
        drop(session);
        self.remove_entry(session_id, &entry);
        Ok(true)
    }
}

pub(crate) struct BrowserSessionCallGuard {
    manager: Arc<BrowserSessions>,
    session_id: String,
    entry: Arc<BrowserSessionEntry>,
}

impl Drop for BrowserSessionCallGuard {
    fn drop(&mut self) {
        self.manager.finish_call(&self.session_id, &self.entry);
    }
}

impl Drop for BrowserSessions {
    fn drop(&mut self) {
        for (session_id, entry) in self.entries.get_mut().drain() {
            entry.close_requested.store(true, Ordering::Release);
            if let Ok(mut session) = entry.session.try_lock() {
                if let Some(mut session) = session.take() {
                    if let Err(error) = session.shutdown() {
                        eprintln!("[browser] gateway shutdown cleanup failed for session {session_id}: {error}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod cdp_request_policy_tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::WebSocketStream;

    async fn next_command(socket: &mut WebSocketStream<TcpStream>) -> serde_json::Value {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("CDP command deadline")
            .expect("CDP stream open")
            .expect("CDP command frame");
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    }

    async fn check_attach(waiting: bool, fetch_succeeds: bool) {
        let workspace = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, mut socket) = tokio::join!(
            async {
                tokio_tungstenite::connect_async(format!("ws://{address}"))
                    .await
                    .unwrap()
                    .0
            },
            async {
                tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
                    .await
                    .unwrap()
            }
        );
        let cdp = CdpDispatcher::new(
            client,
            workspace.path().to_owned(),
            BrowserRequestPolicy {
                allow_network: false,
                workspace_root: workspace.path().to_owned(),
            },
        );
        let attach = tokio::spawn(
            cdp.clone()
                .configure_auto_attached_target(serde_json::json!({
                    "params": {
                        "sessionId": "attached-page",
                        "waitingForDebugger": waiting,
                        "targetInfo": { "type": "page" },
                    },
                })),
        );

        let fetch = next_command(&mut socket).await;
        assert_eq!(fetch["method"], "Fetch.enable");
        assert_eq!(fetch["sessionId"], "attached-page");
        assert_eq!(fetch["params"]["patterns"][0]["requestStage"], "Request");
        let reply = if fetch_succeeds {
            serde_json::json!({ "id": fetch["id"], "result": {} })
        } else {
            serde_json::json!({ "id": fetch["id"], "error": {"code": -32000, "message": "fixture denied Fetch.enable"} })
        };
        socket.send(Message::Text(reply.to_string())).await.unwrap();

        if waiting && fetch_succeeds {
            let resume = next_command(&mut socket).await;
            assert_eq!(resume["method"], "Runtime.runIfWaitingForDebugger");
            assert_eq!(resume["sessionId"], "attached-page");
            let reply = serde_json::json!({ "id": resume["id"], "result": {} });
            socket.send(Message::Text(reply.to_string())).await.unwrap();
        }

        tokio::select! {
            biased;
            command = next_command(&mut socket) => panic!("unexpected CDP command: {command}"),
            finished = attach => finished.unwrap(),
        }
        let disconnected = cdp.disconnected.borrow();
        if fetch_succeeds {
            assert!(disconnected.is_none(), "{disconnected:?}");
        } else {
            assert!(disconnected
                .as_deref()
                .unwrap()
                .contains("fixture denied Fetch.enable"));
        }
    }

    #[tokio::test]
    async fn installs_request_policy_without_resuming_an_existing_target() {
        check_attach(false, true).await;
    }

    #[tokio::test]
    async fn installs_request_policy_before_resuming_apaused_target() {
        check_attach(true, true).await;
    }

    #[tokio::test]
    async fn request_policy_failure_disconnects_without_resuming_the_target() {
        check_attach(true, false).await;
    }
}

#[cfg(all(test, windows))]
mod windows_cleanup_tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    fn lock_file(path: &Path) -> std::fs::File {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(path.join("locked"))
            .unwrap()
    }

    #[test]
    fn empty_temporary_directory_can_be_removed_with_shared_delete_access() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let workspace = tempfile::tempdir().unwrap();
        let mut profile = BrowserProfile::create(workspace.path()).unwrap();
        let handle = std::fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&profile.temp_path)
            .unwrap();
        profile.cleanup().unwrap();
        drop(handle);
        assert!(!profile.path.exists() && !profile.temp_path.exists());
    }

    #[test]
    fn job_contains_immediate_descendants_and_cleans_up_after_leader_exit() {
        let executable = std::env::current_exe().unwrap();
        for already_exited in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let mut profile = BrowserProfile::create(workspace.path()).unwrap();
            let mut command = Command::new(&executable);
            command
                .args([
                    "--exact",
                    "browser::windows_cleanup_tests::job_child_fixture",
                ])
                .env("EXM_TEST_BROWSER_JOB_PROFILE", &profile.path)
                .env("EXM_TEST_BROWSER_JOB_ROLE", "leader")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (mut child, mut job) = spawn_browser(&mut command).unwrap();
            let ready = profile.path.join("ready");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !ready.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(ready.exists(), "浏览器测试子进程没有取得文件锁");
            assert_eq!(job.as_ref().unwrap().active_processes().unwrap(), 2);
            if already_exited {
                assert!(child.wait().unwrap().success());
                assert_eq!(job.as_ref().unwrap().active_processes().unwrap(), 1);
            }
            kill_process_tree(&mut child, &mut job).unwrap();
            assert!(job.is_none());
            assert!(child.try_wait().unwrap().is_some());
            profile.cleanup().unwrap();
            assert!(!profile.path.exists() && !profile.temp_path.exists());
        }
    }

    #[test]
    #[allow(
        clippy::zombie_processes,
        reason = "The leader must exit before its descendant to verify Job Object cleanup of the remaining process tree."
    )]
    fn job_child_fixture() {
        let Some(profile) = std::env::var_os("EXM_TEST_BROWSER_JOB_PROFILE") else {
            return;
        };
        match std::env::var("EXM_TEST_BROWSER_JOB_ROLE").as_deref() {
            Ok("leader") => {
                let _descendant = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "browser::windows_cleanup_tests::job_child_fixture",
                    ])
                    .env("EXM_TEST_BROWSER_JOB_ROLE", "descendant")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                // Child::wait closes the test's pipe, so the leader may exit first.
                let _ = std::io::stdin().read(&mut [0u8; 1]);
            }
            Ok("descendant") => {
                let profile = Path::new(&profile);
                let _lock = lock_file(profile);
                std::fs::write(profile.join("ready"), b"").unwrap();
                // Keep the lock until termination, with a deadline if containment regresses.
                std::thread::sleep(Duration::from_secs(20));
            }
            _ => panic!("浏览器测试子进程缺少角色"),
        }
    }

    #[test]
    fn transient_locks_release_without_removing_another_sessions_profile() {
        let workspace = tempfile::tempdir().unwrap();
        let mut profile = BrowserProfile::create(workspace.path()).unwrap();
        let other = BrowserProfile::create(workspace.path()).unwrap();
        let lock = lock_file(&profile.path);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(lock);
        });
        profile.cleanup().unwrap();
        release.join().unwrap();
        profile.cleanup().unwrap();
        assert!(!profile.path.exists() && !profile.temp_path.exists());
        assert!(other.path.is_dir() && other.temp_path.is_dir());
    }

    #[test]
    fn persistent_lock_is_reported_and_cleanup_can_be_retried() {
        let workspace = tempfile::tempdir().unwrap();
        let mut profile = BrowserProfile::create(workspace.path()).unwrap();
        let lock = lock_file(&profile.temp_path);
        let error = profile.cleanup().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(32));
        assert!(profile.owned && profile.temp_path.is_dir());
        drop(lock);
        profile.cleanup().unwrap();
        assert!(!profile.path.exists() && !profile.temp_path.exists());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture_dir(label: &str) -> PathBuf {
        let dir = Path::new("/tmp/opencode")
            .join(format!("exm-browser-{label}-{}", crate::types::new_id()));
        std::fs::create_dir_all(&dir).expect("创建浏览器启动夹具目录");
        dir
    }

    fn executable(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("browser-fixture.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("写入浏览器启动夹具");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("设置浏览器启动夹具权限");
        path
    }

    fn config(executable: &Path, timeout_secs: u64) -> BrowserConfig {
        BrowserConfig {
            executable: executable.display().to_string(),
            headless: false,
            timeout_secs,
            sandbox: "unsafe-no-sandbox".into(),
            ..BrowserConfig::default()
        }
    }

    fn process_alive(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }

    async fn assert_startup_failure_is_clean(label: &str, script: &str, expected: &str) {
        let dir = fixture_dir(label);
        let marker = dir.join("pid");
        let child_marker = dir.join("child-pid");
        let script = script
            .replace("__MARKER__", &marker.display().to_string())
            .replace("__CHILD_MARKER__", &child_marker.display().to_string());
        let executable = executable(&dir, &script);
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let result = BrowserSession::launch(&config(&executable, 2), &workspace).await;
        let error = match result {
            Ok(_) => panic!("启动失败夹具不应建立 BrowserSession"),
            Err(error) => error,
        };
        let text = error.to_string();
        assert!(text.contains(expected), "{text}");
        assert!(
            text.contains("诊断尾部"),
            "启动错误应带有限诊断尾部：{text}"
        );
        if label == "http" {
            assert!(
                text.contains("loopback CDP bind requested"),
                "启动必须将 CDP 限定到 loopback：{text}"
            );
        }
        if marker.exists() {
            let pid: i32 = std::fs::read_to_string(&marker)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            for _ in 0..100 {
                if !process_alive(pid) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                !process_alive(pid),
                "失败启动不得留下浏览器/脚本孤儿进程 pid={pid}"
            );
        }
        if child_marker.exists() {
            let pid: i32 = std::fs::read_to_string(&child_marker)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            for _ in 0..100 {
                if !process_alive(pid) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                !process_alive(pid),
                "失败启动不得留下浏览器子进程 pid={pid}"
            );
        }
        let profiles = workspace.join(".exmachina/browser");
        if profiles.exists() {
            assert_eq!(
                std::fs::read_dir(&profiles).unwrap().count(),
                0,
                "失败启动不得留下 profile"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 浏览器启动_端口未就绪带诊断并清理进程组() {
        assert_startup_failure_is_clean(
            "port",
            "echo $$ > __MARKER__\necho 'port fixture: bind failed' >&2\nsleep 30 & echo $! > __CHILD_MARKER__\nwait\n",
            "超时",
        )
        .await;
    }

    #[tokio::test]
    async fn 浏览器启动_http失败受统一截止时间约束并清理() {
        let started = std::time::Instant::now();
        assert_startup_failure_is_clean(
            "http",
            r#"echo $$ > __MARKER__
echo 'http fixture: endpoint returns 503' >&2
port=''
for arg in "$@"; do
  case "$arg" in --remote-debugging-address=127.0.0.1) echo 'loopback CDP bind requested' >&2;; esac
  case "$arg" in --remote-debugging-port=*) port="${arg#*=}";; esac
done
exec python3 - "$port" <<'PY'
import http.server
import sys

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(503)
        self.end_headers()

    def log_message(self, *_args):
        pass

http.server.HTTPServer(('127.0.0.1', int(sys.argv[1])), Handler).serve_forever()
PY
"#,
            "503",
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn 浏览器启动_CDP命令等待受总截止时间约束() {
        let started = std::time::Instant::now();
        assert_startup_failure_is_clean(
            "cdp-deadline",
            r#"echo $$ > __MARKER__
echo 'cdp deadline fixture: websocket accepted without replies' >&2
port=''
for arg in "$@"; do
  case "$arg" in --remote-debugging-port=*) port="${arg#*=}";; esac
done
exec python3 - "$port" <<'PY'
import base64
import hashlib
import http.server
import time

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def do_GET(self):
        if self.path == '/json/version':
            body = ('{"webSocketDebuggerUrl":"ws://127.0.0.1:%d/devtools/browser/fixture"}' % self.server.server_port).encode()
            self.send_response(200)
            self.send_header('Content-Length', str(len(body)))
            self.send_header('Content-Type', 'application/json')
            self.end_headers()
            self.wfile.write(body)
            return
        key = self.headers.get('Sec-WebSocket-Key')
        if not key:
            self.send_error(400)
            return
        accept = base64.b64encode(hashlib.sha1((key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').encode()).digest()).decode()
        self.send_response_only(101, 'Switching Protocols')
        self.send_header('Upgrade', 'websocket')
        self.send_header('Connection', 'Upgrade')
        self.send_header('Sec-WebSocket-Accept', accept)
        self.end_headers()
        self.wfile.flush()
        time.sleep(30)

    def log_message(self, *_args):
        pass

server = http.server.ThreadingHTTPServer(('127.0.0.1', int(__import__('sys').argv[1])), Handler)
server.daemon_threads = True
server.serve_forever()
PY
"#,
            "总截止时间",
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn 浏览器启动_正常关闭回收CDP进程和profile() {
        let dir = fixture_dir("success");
        let pid_file = dir.join("pid");
        let args_file = dir.join("args");
        let script_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/browser_cdp_fixture.py");
        let script = format!(
            "echo $$ > '{}'\nprintf '%s\\n' \"$@\" > '{}'\nport=''\nfor arg in \"$@\"; do case \"$arg\" in --remote-debugging-port=*) port=\"${{arg#*=}}\";; esac; done\nexec python3 '{}' \"$port\"\n",
            pid_file.display(),
            args_file.display(),
            script_path.display(),
        );
        let executable = executable(&dir, &script);
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = BrowserSession::launch(&config(&executable, 5), &workspace)
            .await
            .unwrap();
        assert!(session.belongs_to(&workspace));
        let args = std::fs::read_to_string(&args_file).unwrap();
        assert!(args
            .lines()
            .any(|arg| arg == "--remote-debugging-address=127.0.0.1"));
        assert!(!args.lines().any(|arg| arg.contains("0.0.0.0")));
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let profile = session.process.profile.as_ref().unwrap().path.clone();
        assert!(profile.is_dir());
        session.shutdown().unwrap();
        session.shutdown().unwrap();
        for _ in 0..100 {
            if !process_alive(pid) && !profile.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!process_alive(pid), "正常关闭应回收浏览器进程");
        assert!(!profile.exists(), "正常关闭应回收独占 profile");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn 浏览器启动_执行身份与环境清理生效() {
        let temporary = tempfile::Builder::new()
            .prefix("exm-browser-execution-policy-")
            .tempdir_in("/tmp")
            .unwrap();
        let dir = temporary.path().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = dir.join("exec-home");
        let workspace = home.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let executable = executable(
            &dir,
            "echo 'browser identity fixture' >&2\nprintf 'uid=%s gid=%s home=%s secret=%s cwd=%s\\n' \"$(id -u)\" \"$(id -g)\" \"$HOME\" \"${EXM_BROWSER_TEST_SECRET-unset}\" \"$PWD\" >&2\nexit 0\n",
        );
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
        use std::os::unix::ffi::OsStrExt;
        let home_c = std::ffi::CString::new(home.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(home_c.as_ptr(), 65534, 65534) }, 0);
        std::env::set_var("EXM_BROWSER_TEST_SECRET", "browser-env-canary");
        let result = BrowserSession::launch_with_policy(
            &config(&executable, 2),
            &workspace,
            &BrowserLaunchPolicy {
                allow_network: false,
                exec_user: "65534".into(),
                exec_home: home.display().to_string(),
            },
        )
        .await;
        std::env::remove_var("EXM_BROWSER_TEST_SECRET");
        let error = match result {
            Ok(mut session) => {
                let _ = session.shutdown();
                panic!("执行夹具不提供 CDP，应以受限启动失败");
            }
            Err(error) => error,
        };
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("uid=65534"), "{diagnostic}");
        assert!(diagnostic.contains("gid=65534"), "{diagnostic}");
        assert!(
            diagnostic.contains(&format!("home={}", home.display())),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("secret=unset"), "{diagnostic}");
        assert!(!diagnostic.contains("browser-env-canary"));
        assert!(diagnostic.contains(&format!("cwd={}", workspace.display())));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn 浏览器启动_required不在root下静默降级() {
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let dir = fixture_dir("required-root");
        let workspace = dir.join("workspace");
        let marker = dir.join("spawned");
        std::fs::create_dir_all(&workspace).unwrap();
        let executable = executable(&dir, &format!("touch '{}'\n", marker.display()));
        let mut cfg = config(&executable, 2);
        cfg.sandbox = "required".into();
        let error = match BrowserSession::launch(&cfg, &workspace).await {
            Ok(mut session) => {
                let _ = session.shutdown();
                panic!("required 沙箱不应在 root 下启动");
            }
            Err(error) => error,
        };
        assert!(error.to_string().contains("非 root 身份"));
        assert!(!marker.exists(), "拒绝必须发生在浏览器进程启动前");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 浏览器启动_websocket失败带诊断并清理profile() {
        assert_startup_failure_is_clean(
            "websocket",
            r#"echo $$ > __MARKER__
echo 'websocket fixture: handshake will fail' >&2
port=''
for arg in "$@"; do
  case "$arg" in --remote-debugging-port=*) port="${arg#*=}";; esac
done
exec python3 - "$port" <<'PY'
import http.server
import sys

port = int(sys.argv[1])

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != '/json/version':
            self.send_response(404)
            self.end_headers()
            return
        body = ('{"webSocketDebuggerUrl":"ws://127.0.0.1:%d/bad"}' % port).encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass

http.server.HTTPServer(('127.0.0.1', port), Handler).serve_forever()
PY
"#,
            "CDP",
        )
        .await;
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn 浏览器启动_拒绝非loopback的CDP地址() {
        assert_startup_failure_is_clean(
            "remote-cdp",
            r#"echo $$ > __MARKER__
echo 'CDP fixture: remote websocket URL must be rejected' >&2
port=''
for arg in "$@"; do
  case "$arg" in --remote-debugging-port=*) port="${arg#*=}";; esac
done
exec python3 - "$port" <<'PY'
import http.server
import json
import sys

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = json.dumps({'webSocketDebuggerUrl': 'ws://example.invalid:9222/devtools/browser/fixture'}).encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass

http.server.HTTPServer(('127.0.0.1', int(sys.argv[1])), Handler).serve_forever()
PY
"#,
            "不是本地 loopback",
        )
        .await;
    }

    #[tokio::test]
    async fn 浏览器启动_失败不删除未归属的既有profile() {
        let dir = fixture_dir("preexisting-profile");
        let executable = executable(&dir, "echo should-not-run >&2\n");
        let workspace = dir.join("workspace");
        let profile = workspace.join(".exmachina/browser");
        std::fs::create_dir_all(&profile).unwrap();
        let sentinel = profile.join("owner-data");
        std::fs::write(&sentinel, "belongs to existing owner").unwrap();

        let result = BrowserSession::launch(&config(&executable, 1), &workspace).await;
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "belongs to existing owner"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 浏览器会话隔离_拒绝符号链接工作区元数据目录() {
        use std::os::unix::fs::symlink;
        let dir = fixture_dir("profile-symlink");
        let executable = executable(&dir, "echo should-not-run >&2\n");
        let workspace = dir.join("workspace");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, workspace.join(".exmachina")).unwrap();

        let result = BrowserSession::launch(&config(&executable, 1), &workspace).await;
        assert!(result.is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 浏览器会话管理_资源上限和关闭标记隔离() {
        let sessions = Arc::new(BrowserSessions::new());
        let mut calls = Vec::new();
        for index in 0..MAX_BROWSER_SESSIONS {
            let (_, call) = sessions.get_or_create(&format!("task-{index}")).unwrap();
            calls.push(call);
        }
        assert_eq!(sessions.len(), MAX_BROWSER_SESSIONS);
        assert!(sessions.get_or_create("over-limit").is_err());

        let (entry, call) = sessions.get_or_create("task-0").unwrap();
        let held = entry.session.try_lock().unwrap();
        sessions.close_now("task-0").unwrap();
        assert!(entry.close_requested.load(Ordering::Acquire));
        drop(held);
        drop(call);
        drop(calls.remove(0));
        assert_eq!(sessions.len(), MAX_BROWSER_SESSIONS - 1);

        assert!(sessions.close("task-1").await.unwrap());
        let (replacement, replacement_call) = sessions.get_or_create("replacement").unwrap();
        assert!(!replacement.close_requested.load(Ordering::Acquire));
        assert_eq!(sessions.len(), MAX_BROWSER_SESSIONS - 1);
        drop(replacement_call);
    }

    async fn local_storage_fixture() -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let count = stream.read(&mut request).await.unwrap_or_default();
                    let request_line = String::from_utf8_lossy(&request[..count]);
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/");
                    if path == "/redirect" {
                        let response = b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(response).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                    let body: &[u8] = match path {
                        "/final" => b"<!doctype html><title>browser-session-final</title><body>redirected</body>",
                        "/delayed" => b"<!doctype html><title>delayed-fixture</title><script>setTimeout(() => { const node = document.createElement('div'); node.id = 'delayed-ready'; document.body.append(node); }, 180)</script><body>waiting</body>",
                        "/elements" => b"<!doctype html><title>elements-fixture</title><label for='name'>Name</label><input id='name' type='text' required><button>Save</button><button>Save</button><a href='/final'>Continue</a><iframe src='/child'></iframe><script>for (let i = 0; i < 110; i++) { const button = document.createElement('button'); button.textContent = 'Item ' + i; document.body.append(button); }</script>",
                        "/child" => b"<!doctype html><title>child-frame</title><button>Inside frame</button>",
                        _ => b"<!doctype html><title>browser-session-fixture</title><body>isolated</body>",
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{address}/"), task)
    }

    async fn launch_cdp_fixture(label: &str) -> (PathBuf, PathBuf, BrowserSession) {
        let dir = fixture_dir(label);
        let script_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/browser_cdp_fixture.py");
        let script = format!(
            "port=''\nfor arg in \"$@\"; do case \"$arg\" in --remote-debugging-port=*) port=\"${{arg#*=}}\";; esac; done\nexec python3 '{}' \"$port\"\n",
            script_path.display(),
        );
        let executable = executable(&dir, &script);
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let session = BrowserSession::launch(&config(&executable, 10), &workspace)
            .await
            .unwrap();
        (dir, workspace, session)
    }

    #[tokio::test]
    async fn 浏览器stop_不等待页面锁且中止待决_cdp调用() {
        let (dir, workspace, session) = launch_cdp_fixture("independent-stop").await;
        let sessions = Arc::new(BrowserSessions::new());
        let (entry, call_guard) = sessions.get_or_create("task-stop").unwrap();
        entry.bind_dispatcher(&session);
        let pending_map = session.cdp.pending.clone();
        *entry.session.lock().await = Some(session);
        let active_entry = entry.clone();
        let pending = tokio::spawn(async move {
            let session = active_entry.session.lock().await;
            let result = session
                .as_ref()
                .unwrap()
                .cdp
                .command(
                    "Fixture.hang",
                    serde_json::json!({}),
                    None,
                    Duration::from_secs(30),
                )
                .await;
            drop(session);
            drop(call_guard);
            result
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !pending_map.lock().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("测试命令应进入 CDP 等待");

        let started = std::time::Instant::now();
        assert!(sessions.stop("task-stop").await.unwrap());
        let error = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .expect("stop 必须独立中止 CDP 等待")
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("关闭"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(sessions.len(), 1, "stop 保留需重新观察的会话门闩");
        assert_eq!(
            std::fs::read_dir(workspace.join(".exmachina/browser"))
                .unwrap()
                .count(),
            0,
            "stop 后必须删除本会话 profile"
        );
        let (recovery_entry, recovery_guard) = sessions.get_or_create("task-stop").unwrap();
        assert!(recovery_entry.needs_observation.load(Ordering::Acquire));
        assert!(recovery_entry.session.try_lock().unwrap().is_none());
        drop(recovery_guard);
        assert!(sessions.close("task-stop").await.unwrap());
        assert_eq!(sessions.len(), 0, "显式 close 释放 stop 后的资源保留槽");
        assert!(!sessions.stop("task-stop").await.unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 浏览器断连_当前等待失败且显式新观察可重建上下文() {
        let (dir, _workspace, stale) = launch_cdp_fixture("disconnect-before").await;
        let sessions = Arc::new(BrowserSessions::new());
        let (entry, call_guard) = sessions.get_or_create("task-reconnect").unwrap();
        entry.bind_dispatcher(&stale);
        *entry.session.lock().await = Some(stale);
        let stale_command = {
            let session = entry.session.lock().await;
            session
                .as_ref()
                .unwrap()
                .cdp
                .command(
                    "Fixture.sideEffect.disconnect",
                    serde_json::json!({ "kind": "submit" }),
                    None,
                    Duration::from_secs(2),
                )
                .await
        };
        assert!(
            stale_command.is_err(),
            "断连后的活动动作结果必须视为失败/未知"
        );
        let stale_cdp = entry
            .dispatcher
            .lock()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .unwrap();
        let side_effect = stale_cdp.next_event().await.unwrap();
        assert_eq!(side_effect["method"], "Fixture.sideEffect");
        assert_eq!(side_effect["params"]["count"], 1);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !entry
                .dispatcher
                .lock()
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .is_some_and(|cdp| cdp.disconnected.borrow().is_some())
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("CDP 断连必须失效当前会话");
        {
            let mut current = entry.session.lock().await;
            assert!(entry.discard_disconnected(&mut current).unwrap());
            assert!(current.is_none());
        }

        let (replacement_dir, _replacement_workspace, replacement) =
            launch_cdp_fixture("disconnect-after").await;
        assert!(!replacement.is_disconnected());
        entry.bind_dispatcher(&replacement);
        *entry.session.lock().await = Some(replacement);
        let current = entry.session.lock().await;
        current
            .as_ref()
            .unwrap()
            .cdp
            .command(
                "Runtime.evaluate",
                serde_json::json!({ "expression": "document.title" }),
                None,
                Duration::from_secs(2),
            )
            .await
            .expect("新的显式观察调用应在新 CDP 上下文中成功");
        assert!(
            current
                .as_ref()
                .unwrap()
                .cdp
                .try_next_event()
                .await
                .is_none(),
            "新上下文不得重放刚才的提交动作"
        );
        drop(current);
        drop(call_guard);
        assert!(sessions.close("task-reconnect").await.unwrap());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(replacement_dir).unwrap();
    }

    #[tokio::test]
    async fn 浏览器下载_无工具轮询仍执行超限期限和准备过期控制() {
        let (dir, _workspace, mut session) = launch_cdp_fixture("download-watchdog").await;
        let guid = "a1b2-c3d4";
        session.downloads.lock().arm = Some(BrowserDownloadArm {
            tab_id: "owned-tab".to_owned(),
            frame_id: "owned-frame".to_owned(),
            filename: None,
            deadline: tokio::time::Instant::now() + MAX_BROWSER_DOWNLOAD_ARM,
        });
        // Fill the general event queue first. Download safety must not depend
        // on that queue or a model issuing list/wait promptly.
        session
            .cdp
            .command(
                "Fixture.events",
                serde_json::json!({
                    "count": MAX_CDP_EVENTS + 10,
                }),
                None,
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        session
            .cdp
            .command(
                "Fixture.downloadEvents",
                serde_json::json!({ "events": [
            { "method": "Browser.downloadWillBegin", "params": {
                "guid": guid, "frameId": "owned-frame", "suggestedFilename": "large.bin",
            } },
            { "method": "Browser.downloadProgress", "params": {
                "guid": guid, "state": "inProgress", "receivedBytes": 0,
                "totalBytes": MAX_BROWSER_DOWNLOAD_BYTES + 1,
            } },
        ] }),
                None,
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if session.downloads.lock().records[guid].state == "rejected" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("不轮询下载工具也必须取消超限下载");
        let download = session.downloads.lock().records[guid].clone();
        assert!(download.error.unwrap().contains("上限"));
        assert!(download.saved_path.is_none());

        let deadline_guid = "a1b2-c3d5";
        {
            let mut downloads = session.downloads.lock();
            downloads.arm = Some(BrowserDownloadArm {
                tab_id: "owned-tab".to_owned(),
                frame_id: "owned-frame".to_owned(),
                filename: None,
                deadline: tokio::time::Instant::now() + MAX_BROWSER_DOWNLOAD_ARM,
            });
            downloads.capture(&serde_json::json!({ "method": "Browser.downloadWillBegin", "params": {
                "guid": deadline_guid, "frameId": "owned-frame", "suggestedFilename": "slow.bin",
            }}));
            downloads.records.get_mut(deadline_guid).unwrap().deadline =
                tokio::time::Instant::now() + Duration::from_millis(30);
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if session.downloads.lock().records[deadline_guid].state == "rejected" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("独立监控必须取消超过总时长的下载");
        assert!(session.downloads.lock().records[deadline_guid]
            .error
            .as_deref()
            .unwrap()
            .contains("总时长"));
        session
            .command_browser(
                "Browser.setDownloadBehavior",
                serde_json::json!({ "behavior": "allowAndName" }),
            )
            .await
            .unwrap();
        session.downloads.lock().arm = Some(BrowserDownloadArm {
            tab_id: "owned-tab".to_owned(),
            frame_id: "owned-frame".to_owned(),
            filename: None,
            deadline: tokio::time::Instant::now() + Duration::from_millis(30),
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(session.downloads.lock().arm.is_none());
        let controls = session
            .command_browser("Fixture.downloadControls", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(controls["behavior"], "deny");
        assert!(controls["cancels"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(guid)));
        assert!(controls["cancels"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(deadline_guid)));
        session.shutdown().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn cdp分发_并发请求按ID关联且事件不吞响应() {
        let (dir, _workspace, session) = launch_cdp_fixture("dispatcher-correlation").await;
        let cdp = session.cdp.clone();
        let (first, second) = tokio::join!(
            cdp.command(
                "Fixture.batch.first",
                serde_json::json!({}),
                None,
                Duration::from_secs(2),
            ),
            cdp.command(
                "Fixture.batch.second",
                serde_json::json!({}),
                None,
                Duration::from_secs(2),
            ),
        );
        assert_eq!(first.unwrap()["method"], "Fixture.batch.first");
        assert_eq!(second.unwrap()["method"], "Fixture.batch.second");
        let event = session.next_event().await.unwrap();
        assert_eq!(event["method"], "Fixture.interleaved");
        assert_eq!(session.dropped_events(), 0);
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cdp分发_事件队列有界并统计丢弃量() {
        let (dir, _workspace, session) = launch_cdp_fixture("dispatcher-events").await;
        let result = session
            .cdp
            .command(
                "Fixture.events",
                serde_json::json!({ "count": MAX_CDP_EVENTS + 44 }),
                None,
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(result["sent"], MAX_CDP_EVENTS as u64 + 44);
        assert_eq!(session.dropped_events(), 44);
        for expected in 0..MAX_CDP_EVENTS {
            let event = session.next_event().await.unwrap();
            assert_eq!(event["params"]["index"], expected);
        }
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cdp分发_断连通知全部待决请求() {
        let (dir, _workspace, session) = launch_cdp_fixture("dispatcher-disconnect").await;
        let cdp = session.cdp.clone();
        let started = tokio::time::Instant::now();
        let (first, second) = tokio::join!(
            cdp.command(
                "Fixture.wait.first",
                serde_json::json!({}),
                None,
                Duration::from_secs(4),
            ),
            cdp.command(
                "Fixture.wait.second",
                serde_json::json!({}),
                None,
                Duration::from_secs(4),
            ),
        );
        assert!(first.is_err(), "断连时第一个 waiter 必须失败");
        assert!(second.is_err(), "断连时第二个 waiter 必须失败");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "断连必须立即唤醒所有 waiter，而不是等待各自超时"
        );
        assert!(session.cdp.disconnected.borrow().is_some());
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn 浏览器导航_重定向返回最终URL并等待本次加载完成() {
        let Some(executable) = find_browser("") else {
            panic!("4.5 acceptance requires Chromium; run in the workbench target");
        };
        let dir = fixture_dir("navigation-redirect");
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = config(&executable, 5);
        config.headless = true;
        let (base, fixture) = local_storage_fixture().await;
        let mut session = BrowserSession::launch(&config, &workspace).await.unwrap();

        let base = base.trim_end_matches('/');
        let final_url = session.navigate(&format!("{base}/redirect")).await.unwrap();
        assert_eq!(final_url, format!("{base}/final"));
        assert_eq!(session.current_url().await.unwrap(), final_url);
        assert_eq!(
            session.eval("document.title").await.unwrap(),
            "browser-session-final"
        );

        session.navigate(&format!("{base}/delayed")).await.unwrap();
        session
            .wait_for_ready_state("complete", Duration::from_secs(1))
            .await
            .unwrap();
        session
            .wait_for_selector("#delayed-ready", Duration::from_secs(2))
            .await
            .unwrap();
        session
            .wait_for_url(&format!("{base}/delayed"), Duration::from_secs(1))
            .await
            .unwrap();

        let operation_config = BrowserConfig {
            timeout_secs: 2,
            sandbox: "unsafe-no-sandbox".into(),
            ..Default::default()
        };
        let mut timed_session = BrowserSession::launch(&operation_config, &workspace)
            .await
            .unwrap();
        let timeout_started = tokio::time::Instant::now();
        assert!(timed_session
            .wait_for_url("http://127.0.0.1:1/never", Duration::from_secs(10))
            .await
            .is_err());
        assert!(timeout_started.elapsed() < Duration::from_secs(3));
        timed_session.shutdown().unwrap();

        let started = tokio::time::Instant::now();
        let timeout = session
            .wait_for_selector("#never-arrives", Duration::from_millis(150))
            .await;
        assert!(timeout.is_err(), "不存在的元素必须明确超时");
        assert!(started.elapsed() < Duration::from_secs(1));
        session.shutdown().unwrap();
        fixture.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 浏览器导航_网络失败和等待超时不能回报旧页面成功() {
        let Some(executable) = find_browser("") else {
            panic!("4.5 acceptance requires Chromium; run in the workbench target");
        };
        let dir = fixture_dir("navigation-failure");
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = config(&executable, 5);
        config.headless = true;
        let (base, fixture) = local_storage_fixture().await;
        let mut session = BrowserSession::launch(&config, &workspace).await.unwrap();
        let old_url = session.navigate(&format!("{base}/")).await.unwrap();

        let unavailable = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let unavailable_addr = unavailable.local_addr().unwrap();
        drop(unavailable);
        let failed = session
            .navigate(&format!("http://{unavailable_addr}/unreachable"))
            .await;
        assert!(failed.is_err(), "导航失败必须显式返回错误");
        assert_ne!(session.current_url().await.unwrap(), old_url);

        let timeout = session
            .wait_for_url("http://127.0.0.1:1/never", Duration::from_millis(120))
            .await;
        assert!(timeout.is_err(), "旧页面 URL 不能满足新等待条件");
        session.shutdown().unwrap();
        fixture.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn 浏览器观察定位_元素引用绑定文档并拒绝歧义和过期引用() {
        let Some(executable) = find_browser("") else {
            panic!("4.6 acceptance requires Chromium; run in the workbench target");
        };
        let dir = fixture_dir("element-observation");
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = config(&executable, 5);
        config.headless = true;
        let (base, fixture) = local_storage_fixture().await;
        let base = base.trim_end_matches('/');
        let mut session = BrowserSession::launch(&config, &workspace).await.unwrap();
        session.navigate(&format!("{base}/elements")).await.unwrap();

        let version = session.main_frame_version().await.unwrap();
        for index in 0..(MAX_ELEMENT_REFERENCES - 100) {
            session.element_references.insert(
                format!("seed-{index}"),
                BrowserElementReference {
                    tab_id: session.active_tab_id.clone().unwrap(),
                    frame_id: version.0.clone(),
                    loader_id: version.1.clone(),
                    navigation_epoch: session.navigation_epoch,
                    page_revision: 0,
                    node_key: String::new(),
                    selector: String::new(),
                    role: String::new(),
                    name: String::new(),
                },
            );
        }

        let observed = session.observe_page().await.unwrap();
        assert_eq!(observed["title"], "elements-fixture");
        assert_eq!(observed["frameSupport"], "main_frame_only");
        assert!(observed["unsupportedChildFrames"].as_u64().unwrap() >= 1);
        assert!(observed["totalElements"].as_u64().unwrap() > 100);
        assert_eq!(observed["elements"].as_array().unwrap().len(), 100);
        assert_eq!(observed["truncated"], true);
        assert!(observed["elements"].as_array().unwrap().iter().any(|item| {
            item["role"] == "textbox" && item["name"] == "Name" && item["state"]["required"] == true
        }));
        assert!(
            observed["elements"].as_array().unwrap().iter().all(|item| {
                item["ref"]
                    .as_str()
                    .is_some_and(|reference| session.element_references.contains_key(reference))
            }),
            "同批页面观察生成的引用不能因缓存达到上限而互相淘汰"
        );

        let ambiguous = session
            .locate_element(Some("button"), Some("Save"), None, None, None)
            .await
            .unwrap_err();
        assert!(ambiguous.to_string().contains("不唯一"));
        let missing = session
            .locate_element(Some("button"), Some("Missing"), None, None, None)
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("未命中"));

        let element = session
            .locate_element(Some("textbox"), Some("Name"), None, None, None)
            .await
            .unwrap();
        let reference = element["ref"].as_str().unwrap();
        assert_eq!(
            session.resolve_element_reference(reference).await.unwrap()["name"],
            "Name"
        );
        session
            .eval("(() => { const old = document.querySelector('#name'); const replacement = old.cloneNode(true); old.replaceWith(replacement); return 'replaced'; })()")
            .await
            .unwrap();
        let replaced = session
            .resolve_element_reference(reference)
            .await
            .unwrap_err();
        assert!(
            replaced.to_string().contains("过期") || replaced.to_string().contains("失效"),
            "同一 document 中 DOM 节点替换后必须使旧引用失效：{replaced}"
        );

        let navigation_reference = session
            .locate_element(Some("textbox"), Some("Name"), None, None, None)
            .await
            .unwrap()["ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let tree = session
            .command("Page.getFrameTree", serde_json::json!({}))
            .await
            .unwrap();
        let child_frame = tree["frameTree"]["childFrames"][0]["frame"]["id"]
            .as_str()
            .unwrap();
        let frame_error = session
            .locate_element(None, None, Some("Inside frame"), None, Some(child_frame))
            .await
            .unwrap_err();
        assert!(frame_error.to_string().contains("不支持子 frame"));

        session.navigate(&format!("{base}/final")).await.unwrap();
        let stale = session
            .resolve_element_reference(&navigation_reference)
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("过期"));
        session.shutdown().unwrap();
        fixture.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn 浏览器会话隔离_同工作区cookie和localStorage互不影响() {
        let Some(executable) = find_browser("") else {
            eprintln!("[skip] Chromium unavailable; isolated-browser runtime validation requires workbench target");
            return;
        };
        let dir = fixture_dir("parallel-sessions");
        let workspace = dir.join("workspace");
        let other_workspace = dir.join("other-workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&other_workspace).unwrap();
        let mut config = config(&executable, 20);
        config.headless = true;
        let (url, fixture) = local_storage_fixture().await;
        let sessions = Arc::new(BrowserSessions::new());
        let (first_entry, first_call) = sessions.get_or_create("task-first").unwrap();
        let (second_entry, second_call) = sessions.get_or_create("task-second").unwrap();
        let first = BrowserSession::launch(&config, &workspace).await.unwrap();
        let second = BrowserSession::launch(&config, &workspace).await.unwrap();
        let first_profile = first.process.profile.as_ref().unwrap().path.clone();
        let second_profile = second.process.profile.as_ref().unwrap().path.clone();
        *first_entry.session.lock().await = Some(first);
        *second_entry.session.lock().await = Some(second);
        assert_ne!(
            first_profile, second_profile,
            "同工作区也必须分配独立 profile"
        );

        first_entry
            .session
            .lock()
            .await
            .as_mut()
            .unwrap()
            .navigate(&url)
            .await
            .unwrap();
        second_entry
            .session
            .lock()
            .await
            .as_mut()
            .unwrap()
            .navigate(&url)
            .await
            .unwrap();
        first_entry
            .session
            .lock()
            .await
            .as_mut()
            .unwrap()
            .eval("localStorage.setItem('owner','first'); document.cookie='owner=first; path=/'")
            .await
            .unwrap();
        let second_state = second_entry
            .session
            .lock()
            .await
            .as_mut()
            .unwrap()
            .eval("JSON.stringify([localStorage.getItem('owner'),document.cookie])")
            .await
            .unwrap();
        assert_eq!(
            second_state, "[null,\"\"]",
            "另一个会话不得读取 cookie/localStorage"
        );
        second_entry
            .session
            .lock()
            .await
            .as_mut()
            .unwrap()
            .eval("localStorage.setItem('owner','second'); document.cookie='owner=second; path=/'")
            .await
            .unwrap();
        let first_state = first_entry
            .session
            .lock()
            .await
            .as_mut()
            .unwrap()
            .eval("JSON.stringify([localStorage.getItem('owner'),document.cookie])")
            .await
            .unwrap();
        assert_eq!(first_state, "[\"first\",\"owner=first\"]");

        // Rebinding one task to another project closes only its prior profile.
        let mut first = first_entry.session.lock().await.take().unwrap();
        first.shutdown().unwrap();
        assert!(!first_profile.exists(), "关闭第一个会话只清理其 profile");
        assert!(
            second_profile.exists(),
            "关闭第一个会话不得清理另一个 profile"
        );
        let switched = BrowserSession::launch(&config, &other_workspace)
            .await
            .unwrap();
        assert!(switched.belongs_to(&other_workspace));
        let switched_profile = switched.process.profile.as_ref().unwrap().path.clone();
        *first_entry.session.lock().await = Some(switched);
        assert_eq!(
            second_entry
                .session
                .lock()
                .await
                .as_mut()
                .unwrap()
                .eval("document.title")
                .await
                .unwrap(),
            "browser-session-fixture"
        );
        assert!(sessions.close("task-second").await.unwrap());
        assert!(!sessions.close("task-second").await.unwrap());
        assert!(!second_profile.exists());
        sessions.close_now("task-first").unwrap();
        assert!(!sessions.close("task-first").await.unwrap());
        assert!(!switched_profile.exists());
        drop(first_call);
        drop(second_call);
        fixture.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 浏览器启动_诊断只保留有界尾部() {
        let tail = DiagnosticTail::default();
        tail.push(&vec![b'x'; DIAGNOSTIC_TAIL_BYTES * 2]);
        tail.push(b"latest diagnostic");
        let text = tail.text();
        assert!(text.len() <= DIAGNOSTIC_TAIL_BYTES);
        assert!(text.ends_with("latest diagnostic"));
    }

    #[test]
    fn 下载文件名_净化网页路径拒绝用户路径并保留不覆盖后缀() {
        assert_eq!(
            safe_download_filename("../../report name.pdf", true).unwrap(),
            "report_name.pdf"
        );
        assert_eq!(safe_download_filename("CON.txt", true).unwrap(), "_CON.txt");
        assert!(safe_download_filename("../outside.txt", false).is_err());
        assert!(safe_download_filename("..", false).is_err());
        assert_eq!(
            download_filename_with_suffix("report.pdf", 2),
            "report (2).pdf"
        );
        assert!(safe_download_guid("a1b2-c3d4"));
        assert!(!safe_download_guid("../outside"));
    }
}
