//! 可选、默认未装配的 Linux Docker-compatible CLI 后端。
//!
//! 本文件不探测 PATH、不读取 Docker 环境/凭据，也不以 daemon 自报能力签发 Ready。
//! 宿主必须先独立验证完整政策，再通过不可选的 current-host 核验器装配实例。
//! 运行时只创建一次；任何控制请求被丢弃、断连或回执有歧义均永久保留 unknown。
//! Drop 不等待、不启动后台清理、不删除容器；原 holder/上层耐久账本保留清理责任。

use super::*;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

const CLI_OUTPUT_LIMIT: usize = 65_536;
// 冷启动 OCI runtime 的实际控制可能超过 750ms，仍限定单次最多 2s。
const CLI_TIMEOUT_MAX_MS: u64 = 2_000;
#[cfg(target_os = "linux")]
const ARTIFACT_FILE_LIMIT: u64 = 8 * 1024 * 1024;
#[cfg(target_os = "linux")]
const ARTIFACT_TOTAL_LIMIT: u64 = 64 * 1024 * 1024;
#[cfg(target_os = "linux")]
const WORKSPACE_ENTRY_LIMIT: usize = 16_384;
#[cfg(target_os = "linux")]
const RUNTIME_FILE_LIMIT: u64 = 128 * 1024 * 1024;
#[cfg(target_os = "linux")]
const WORKSPACE_TARGET: &str = "/workspace";
const CONTROL_TOTAL_MS: u64 = 2_500;
/// 固定镜像内必须经宿主独立核验的 GNU timeout；作为 PID 1 的硬运行时长闸门。
/// 宿主 wall deadline 更早失效时仍立即取消，不能把 wrapper 的退出当作成功证明。
const DEADLINE_PROGRAM: &str = "/usr/bin/timeout";

/// 仅由宿主配置提供；不是请求 DTO，也不实现 Serde/Clone。
pub struct ContainerRuntimeConfig {
    pub runtime_path: PathBuf,
    /// 事先批准的 runtime ELF 文件摘要；不是调用 --version 得到的证明。
    pub runtime_sha256: String,
    /// 明确的本机 Unix socket；禁止 DOCKER_HOST、context、TCP 和环境回退。
    pub daemon_socket: PathBuf,
    /// 宿主专用、0700、空目录，且不位于任何作业工作区内。
    pub client_config_dir: PathBuf,
    pub image: String,
    /// 固定具体平台，不能由 daemon 自动换平台或隐式执行 binfmt 模拟器。
    pub platform: String,
    pub uid: u32,
    pub gid: u32,
    pub max_memory_mb: u64,
    pub max_processes: u32,
    pub max_timeout_ms: u64,
    pub tmpfs_mb: u64,
    pub control_timeout_ms: u64,
    /// 当前宿主登记代际的不可复用 nonce；读取旧 JSON 不能生成或恢复它。
    pub host_nonce: String,
}

/// 当前宿主核验输入；字段只读，不提供 bool-ready/JSON 补票工厂。
pub struct ContainerRuntimeBinding {
    config: ContainerRuntimeConfig,
    policy_sha256: String,
}

impl ContainerRuntimeBinding {
    pub fn config(&self) -> &ContainerRuntimeConfig {
        &self.config
    }

    pub fn policy_sha256(&self) -> &str {
        &self.policy_sha256
    }
}

/// 宿主独立登记 lease 的桥接点。实现者必须核验完整 descriptor、当前宿主
/// nonce/epoch、固定可执行文件摘要、daemon 本机身份和已批准镜像隔离证据。
/// 镜像证据还必须覆盖固定 `/usr/bin/timeout` PID 1、seccomp/cgroup 强制语义，
/// 以及批准工作区及父路径不含其他会话凭据、没有外部替换或并发写入者的宿主隔离边界。
/// 这是无 I/O、有界的当前登记检查；外部隔离验收应在签发 lease 前完成。
/// 适配器/容器/模型的自报 Ready、loopback 或 Docker 存在均不能替代该证明。
pub trait ContainerBackendVerification: Send + Sync {
    fn check_current(
        &self,
        descriptor: &ExecutionBackendDescriptor,
        runtime: &ContainerRuntimeBinding,
    ) -> Result<(), String>;
}

fn lowercase_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn pinned_image(value: &str) -> bool {
    let Some((name, digest)) = value.split_once("@sha256:") else {
        return false;
    };
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('-')
        && !name.starts_with('/')
        && !name.starts_with('.')
        && !name.ends_with('/')
        && !name.contains("..")
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'/' | b'.' | b'_' | b'-' | b':')
        })
        && lowercase_digest(digest)
}

fn clean_absolute(path: &Path) -> bool {
    path.to_str().is_some_and(|raw| {
        valid_job_path(raw)
            && raw != "/"
            && !raw.contains(',')
            && !raw.contains('\\')
            && !raw.contains("//")
            && !raw.contains("/./")
            && !raw.ends_with('/')
            && !raw.ends_with("/.")
            && !path
                .components()
                .any(|part| matches!(part, Component::CurDir))
    })
}

fn validate_config(config: &ContainerRuntimeConfig) -> Result<(), String> {
    if !clean_absolute(&config.runtime_path)
        || !clean_absolute(&config.daemon_socket)
        || !clean_absolute(&config.client_config_dir)
        || config.runtime_path == config.daemon_socket
        || config.runtime_path.starts_with(&config.client_config_dir)
        || config.daemon_socket.starts_with(&config.client_config_dir)
        || !lowercase_digest(&config.runtime_sha256)
        || !pinned_image(&config.image)
        || !matches!(config.platform.as_str(), "linux/amd64" | "linux/arm64")
        || config.uid == 0
        || config.gid == 0
        || config.max_memory_mb == 0
        || config.max_memory_mb > 1_048_576
        || config.max_processes == 0
        || config.max_processes > 65_536
        || config.max_timeout_ms == 0
        || config.max_timeout_ms > 3_600_000
        || config.tmpfs_mb == 0
        || config.tmpfs_mb > 64
        || config.tmpfs_mb > config.max_memory_mb
        || config.control_timeout_ms == 0
        || config.control_timeout_ms > CLI_TIMEOUT_MAX_MS
        || !valid_backend_id(&config.host_nonce)
    {
        return Err(
            "容器政策必须固定绝对 runtime/摘要、本机 socket、非 root 身份、镜像摘要和有界资源"
                .into(),
        );
    }
    Ok(())
}

fn policy_digest(config: &ContainerRuntimeConfig) -> Result<String, String> {
    validate_config(config)?;
    let bytes = serde_json::to_vec(&(
        (
            "exm-container-cli-policy-v1",
            DEADLINE_PROGRAM,
            CLI_OUTPUT_LIMIT,
            CONTROL_TOTAL_MS,
        ),
        &config.runtime_path,
        &config.runtime_sha256,
        &config.daemon_socket,
        &config.client_config_dir,
        &config.image,
        &config.platform,
        (config.uid, config.gid),
        (
            config.max_memory_mb,
            config.max_processes,
            config.max_timeout_ms,
        ),
        (config.tmpfs_mb, config.control_timeout_ms),
        &config.host_nonce,
    ))
    .map_err(|_| "固定容器政策无法编码".to_string())?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn descriptor_for(
    config: &ContainerRuntimeConfig,
    readiness: BackendReadiness,
) -> Result<ExecutionBackendDescriptor, String> {
    let digest = policy_digest(config)?;
    Ok(backend(
        "container",
        BackendKind::Container,
        &format!("固定隔离容器（政策 {digest}）"),
        BackendCapabilities {
            platforms: ["linux".to_string()].into_iter().collect(),
            // 这里只实现固定 argv 的 terminal，不借镜像名称声明其他工具/浏览器就绪。
            tools: tools(&["terminal"]),
            network: NetworkRequirement::none(),
            network_enforced: true,
            mounts: MountCapability {
                supported: true,
                project_only: true,
                docker_socket: false,
                writable: true,
            },
            identity: IdentityCapability {
                uid_gid: true,
                privileged: false,
            },
            resources: ResourceCapability {
                memory_mb: Some(config.max_memory_mb),
                processes: Some(config.max_processes),
                max_timeout_ms: config.max_timeout_ms,
            },
            persistence: PersistenceCapability::ProjectWorkspace,
            cancellation: true,
            browser: BrowserCapability::Unsupported,
            isolated: true,
        },
        readiness,
    ))
}

#[cfg(target_os = "linux")]
pub use linux::ContainerBackendLauncher;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use serde::Deserialize;
    use std::ffi::CString;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncRead, AsyncReadExt};
    use tokio::time::Instant;

    const INSPECT_FORMAT: &str = "{{json .}}";
    const LABEL_PREFIX: &str = "org.exmachina.execution.";

    #[derive(Clone, PartialEq, Eq)]
    struct FileStamp {
        dev: u64,
        ino: u64,
        mode: u32,
        uid: u32,
        gid: u32,
        len: u64,
        mtime: (i64, i64),
        ctime: (i64, i64),
    }

    fn safe_mount_paths(project: &Path, mount: &MountRequest) -> bool {
        let path = Path::new(&mount.host_path);
        clean_absolute(project)
            && clean_absolute(path)
            && path.starts_with(project)
            && !["/dev", "/proc", "/sys", "/run", "/etc", "/var"]
                .iter()
                .any(|root| project == Path::new(root))
            && !is_docker_socket(&mount.host_path)
    }

    impl FileStamp {
        fn of(meta: &std::fs::Metadata) -> Self {
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
                mode: meta.mode(),
                uid: meta.uid(),
                gid: meta.gid(),
                len: meta.len(),
                mtime: (meta.mtime(), meta.mtime_nsec()),
                ctime: (meta.ctime(), meta.ctime_nsec()),
            }
        }

        fn same_directory(&self, meta: &std::fs::Metadata) -> bool {
            meta.is_dir()
                && self.dev == meta.dev()
                && self.ino == meta.ino()
                && self.mode == meta.mode()
                && self.uid == meta.uid()
                && self.gid == meta.gid()
        }
    }

    struct HostPins {
        executable: File,
        executable_stamp: FileStamp,
        socket_stamp: FileStamp,
        client_dir: File,
        client_stamp: FileStamp,
    }

    fn proc_path(file: &File) -> String {
        // 使用 holder 的 fd，而不是执行后已经 CLOEXEC 关闭的 child fd。
        format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd())
    }

    async fn exact_path(path: &Path) -> Result<(), String> {
        if !clean_absolute(path) {
            return Err("容器宿主路径不满足固定绝对路径边界".into());
        }
        let mut cursor = PathBuf::new();
        for part in path.components() {
            cursor.push(part);
            let meta = tokio::fs::symlink_metadata(&cursor)
                .await
                .map_err(|_| "容器宿主路径不可核验")?;
            if meta.file_type().is_symlink() {
                return Err("容器宿主路径含符号链接或可漂移别名".into());
            }
        }
        let canonical = tokio::fs::canonicalize(path)
            .await
            .map_err(|_| "容器宿主路径不可规范化")?;
        if canonical != path {
            return Err("容器宿主路径必须已经 canonical".into());
        }
        Ok(())
    }

    async fn root_owned_parents(path: &Path) -> Result<(), String> {
        let mut current = path.parent();
        while let Some(parent) = current {
            let meta = tokio::fs::symlink_metadata(parent)
                .await
                .map_err(|_| "runtime/socket 父目录不可核验")?;
            if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                return Err(
                    "runtime/socket 必须位于 root 持有且组/其他用户不可改写的父目录链".into(),
                );
            }
            current = parent.parent();
        }
        Ok(())
    }

    async fn open_directory(path: &Path) -> Result<File, String> {
        exact_path(path).await?;
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .await
            .map_err(|_| "容器目录无法固定")?;
        Ok(file.into_std().await)
    }

    async fn empty_private_dir(file: &File, path: &Path, stamp: &FileStamp) -> Result<(), String> {
        let meta = tokio::fs::symlink_metadata(path)
            .await
            .map_err(|_| "容器客户端私目录不可核验")?;
        // SAFETY: geteuid 不读环境，也不更改进程身份。
        if !stamp.same_directory(&meta)
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o777 != 0o700
        {
            return Err("容器客户端目录身份或私有权限变化".into());
        }
        let mut entries = tokio::fs::read_dir(proc_path(file))
            .await
            .map_err(|_| "容器客户端私目录不可读")?;
        if entries
            .next_entry()
            .await
            .map_err(|_| "容器客户端私目录不可读")?
            .is_some()
        {
            return Err("容器客户端目录必须为空；不读取 context、凭据或插件配置".into());
        }
        Ok(())
    }

    impl HostPins {
        async fn check_open_directory_ancestry(
            &self,
            config: &ContainerRuntimeConfig,
        ) -> Result<(), String> {
            // runtime/socket 均由 root 父目录保护；客户端目录仅使用已固定 fd，
            // 更换同名路径不会把别的 credential/config 带入 CLI。
            exact_path(&config.runtime_path).await?;
            exact_path(&config.daemon_socket).await?;
            root_owned_parents(&config.runtime_path).await?;
            root_owned_parents(&config.daemon_socket).await
        }

        async fn open(config: &ContainerRuntimeConfig) -> Result<Self, String> {
            let expected_platform = match std::env::consts::ARCH {
                "x86_64" => "linux/amd64",
                "aarch64" => "linux/arm64",
                _ => return Err("当前 Linux 架构没有受支持的原生容器平台".into()),
            };
            if config.platform != expected_platform {
                return Err("容器平台必须匹配当前宿主原生架构；不使用透明模拟器".into());
            }
            exact_path(&config.runtime_path).await?;
            root_owned_parents(&config.runtime_path).await?;
            let runtime = tokio::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(&config.runtime_path)
                .await
                .map_err(|_| "固定容器 runtime 无法打开")?;
            let meta = runtime
                .metadata()
                .await
                .map_err(|_| "固定 runtime 元数据不可核验")?;
            if !meta.is_file()
                || meta.uid() != 0
                || meta.mode() & 0o6022 != 0
                || meta.mode() & 0o111 == 0
                || meta.len() > RUNTIME_FILE_LIMIT
            {
                return Err(
                    "固定 runtime 必须是 root 持有、不可由组/其他人修改的有界可执行常规文件".into(),
                );
            }
            let executable_stamp = FileStamp::of(&meta);
            let mut runtime = runtime;
            let mut hash = Sha256::new();
            // 大块有界读取，避免对固定 ELF 的每 8 KiB 都派发一次阻塞 I/O。
            let mut buf = vec![0u8; 1024 * 1024];
            let mut size = 0u64;
            let mut magic = Vec::new();
            loop {
                let count = runtime
                    .read(&mut buf)
                    .await
                    .map_err(|_| "固定 runtime 摘要不可读取")?;
                if count == 0 {
                    break;
                }
                size = size.saturating_add(count as u64);
                if size > RUNTIME_FILE_LIMIT {
                    return Err("固定 runtime 超过大小边界".into());
                }
                if magic.len() < 4 {
                    let prefix = count.min(4 - magic.len());
                    magic.extend_from_slice(&buf[..prefix]);
                }
                hash.update(&buf[..count]);
            }
            if magic.as_slice() != b"\x7fELF"
                || format!("{:x}", hash.finalize()) != config.runtime_sha256
                || FileStamp::of(
                    &runtime
                        .metadata()
                        .await
                        .map_err(|_| "runtime 最终元数据不可读")?,
                ) != executable_stamp
            {
                return Err("runtime ELF/完整摘要与宿主批准文件不一致".into());
            }
            exact_path(&config.daemon_socket).await?;
            root_owned_parents(&config.daemon_socket).await?;
            let socket = tokio::fs::symlink_metadata(&config.daemon_socket)
                .await
                .map_err(|_| "固定 daemon socket 不可读")?;
            if !socket.file_type().is_socket() || socket.uid() != 0 || socket.mode() & 0o002 != 0 {
                return Err("仅支持宿主明确批准、root 持有的本机 Unix daemon socket".into());
            }
            let client_dir = open_directory(&config.client_config_dir).await?;
            let client_stamp = FileStamp::of(
                &client_dir
                    .metadata()
                    .map_err(|_| "客户端目录元数据不可读")?,
            );
            empty_private_dir(&client_dir, &config.client_config_dir, &client_stamp).await?;
            Ok(Self {
                executable: runtime.into_std().await,
                executable_stamp,
                socket_stamp: FileStamp::of(&socket),
                client_dir,
                client_stamp,
            })
        }

        async fn check(&self, config: &ContainerRuntimeConfig) -> Result<(), String> {
            self.check_open_directory_ancestry(config).await?;
            exact_path(&config.client_config_dir).await?;
            let runtime = tokio::fs::symlink_metadata(&config.runtime_path)
                .await
                .map_err(|_| "runtime 路径已变化")?;
            let held = self
                .executable
                .metadata()
                .map_err(|_| "原 runtime 文件句柄不可核验")?;
            let socket = tokio::fs::symlink_metadata(&config.daemon_socket)
                .await
                .map_err(|_| "daemon socket 已变化")?;
            if FileStamp::of(&runtime) != self.executable_stamp
                || FileStamp::of(&held) != self.executable_stamp
                || FileStamp::of(&socket) != self.socket_stamp
            {
                return Err("固定 runtime/socket 身份或字节代际已变化；不重新探测或换宿主".into());
            }
            empty_private_dir(
                &self.client_dir,
                &config.client_config_dir,
                &self.client_stamp,
            )
            .await
        }
    }

    enum PinnedDirectory {
        Held(File),
        #[cfg(test)]
        Fixture,
    }

    impl PinnedDirectory {
        fn held(&self) -> Result<&File, String> {
            match self {
                Self::Held(file) => Ok(file),
                #[cfg(test)]
                Self::Fixture => {
                    Err("Fixture directories cannot prove file bytes or mount identity".into())
                }
            }
        }
    }

    struct WorkspacePin {
        path: PathBuf,
        project: PathBuf,
        directory: PinnedDirectory,
        stamp: FileStamp,
        read_only: bool,
    }

    impl WorkspacePin {
        fn held_path(&self) -> String {
            match &self.directory {
                PinnedDirectory::Held(file) => proc_path(file),
                #[cfg(test)]
                PinnedDirectory::Fixture => "/proc/fixture/fd/3".into(),
            }
        }

        fn mount_source(&self) -> String {
            self.path.to_string_lossy().into_owned()
        }

        async fn check(&self) -> Result<(), String> {
            let directory = self.directory.held()?;
            exact_path(&self.project).await?;
            exact_path(&self.path).await?;
            let meta = tokio::fs::symlink_metadata(&self.path)
                .await
                .map_err(|_| "原项目工作区不可核验")?;
            let held = directory.metadata().map_err(|_| "原项目目录句柄不可核验")?;
            if !self.stamp.same_directory(&meta) || !self.stamp.same_directory(&held) {
                return Err("原项目工作区已换对象；不把旧作业签给新路径".into());
            }
            Ok(())
        }
    }

    async fn workspace_for(
        job: &PreparedJob,
        binding: &ContainerRuntimeBinding,
    ) -> Result<WorkspacePin, String> {
        let project = PathBuf::from(
            job.spec
                .execution
                .workspace
                .project_root
                .as_ref()
                .ok_or("容器作业必须冻结项目根")?,
        );
        let [mount] = job.selection.mounts.as_slice() else {
            return Err("容器只接受一个显式批准的项目工作区挂载".into());
        };
        let path = PathBuf::from(&mount.host_path);
        exact_path(&project).await?;
        exact_path(&path).await?;
        if !safe_mount_paths(&project, mount)
            || (job.spec.operation == JobOperation::Read && !mount.read_only)
        {
            return Err("容器工作区越界、包含宿主根/控制路径或把只读任务扩大为可写挂载".into());
        }
        let config = binding.config();
        for private in [
            Some(config.runtime_path.as_path()),
            Some(config.daemon_socket.as_path()),
            Some(config.client_config_dir.as_path()),
            job.spec
                .execution
                .workspace
                .cache_root
                .as_ref()
                .map(Path::new),
            job.spec
                .execution
                .workspace
                .state_root
                .as_ref()
                .map(Path::new),
        ]
        .into_iter()
        .flatten()
        {
            exact_path(private).await?;
            if private.starts_with(&path) || path.starts_with(private) {
                return Err("工作区与宿主 runtime/socket/客户端凭据或控制缓存目录重叠".into());
            }
        }
        let directory = open_directory(&path).await?;
        let stamp = FileStamp::of(&directory.metadata().map_err(|_| "项目目录元数据不可读")?);
        let pin = WorkspacePin {
            path,
            project,
            directory: PinnedDirectory::Held(directory),
            stamp,
            read_only: mount.read_only,
        };
        scan_workspace(&pin).await?;
        pin.check().await?;
        Ok(pin)
    }

    async fn scan_workspace(workspace: &WorkspacePin) -> Result<(), String> {
        let mut pending = vec![workspace.held_path()];
        let mut visited = 0usize;
        while let Some(path) = pending.pop() {
            let mut entries = tokio::fs::read_dir(path)
                .await
                .map_err(|_| "工作区边界扫描不可完整读取")?;
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|_| "工作区边界扫描中断")?
            {
                visited += 1;
                if visited > WORKSPACE_ENTRY_LIMIT {
                    return Err("工作区条目超过有界安全扫描上限".into());
                }
                let meta = tokio::fs::symlink_metadata(entry.path())
                    .await
                    .map_err(|_| "工作区条目不可核验")?;
                if meta.file_type().is_symlink()
                    || (!meta.is_file() && !meta.is_dir())
                    || (meta.is_file() && meta.nlink() != 1)
                    || entry.file_name() == "docker.sock"
                {
                    return Err(
                        "工作区含链接、socket、设备或非独占常规文件；拒绝暴露宿主 IPC/文件别名"
                            .into(),
                    );
                }
                if meta.is_dir() {
                    pending.push(entry.path().to_string_lossy().into_owned());
                }
            }
        }
        Ok(())
    }

    fn validate_prepared(
        job: &PreparedJob,
        descriptor: &ExecutionBackendDescriptor,
        binding: &ContainerRuntimeBinding,
    ) -> Result<(), String> {
        let spec = &job.spec;
        let selection = &job.selection;
        let config = binding.config();
        if selection.backend != *descriptor
            || !descriptor.ready()
            || spec.backend_id != descriptor.id
            || selection.schema_version != EXEC_BACKEND_SCHEMA_VERSION
            || spec.execution != job.authority.execution
            || spec.execution != job.request.execution
            || spec.project_id != job.authority.project_id
            || spec.project_id != job.request.project_id
            || spec.project_id.is_none()
            || spec.project_id != selection.binding.project_id
            || selection.binding.root_execution_id != spec.execution.root_execution_id
            || selection.binding.execution_id != spec.execution.execution_id
            || selection.binding.session_id != spec.execution.session_id
            || selection.network != job.request.network
            || selection.mounts != job.request.mounts
            || selection.identity != job.authority.identity
            || selection.identity != job.request.identity
            || selection.resources != job.request.resources
            || selection.browser
            || job.request.browser
            || selection.isolation_required != job.request.isolation_required
            || selection.network != NetworkRequirement::none()
            || spec.execution.ensure_current().is_err()
            || spec.execution.cancellation.explicitly_cancelled
            || !spec.execution.budget.can_consume(1)
            || selection.identity
                != (IdentityRequest {
                    uid: Some(config.uid),
                    gid: Some(config.gid),
                    elevated: false,
                })
            || !job.request.required_tools.contains("terminal")
            || !spec.execution.authorization.allows("terminal")
            || !valid_backend_id(&spec.operation_id)
            || ((job.request.external_effects || job.authority.external_effects)
                && !spec.execution.authorization.allow_external_writes)
            || job
                .request
                .required_tools
                .iter()
                .any(|tool| !spec.execution.authorization.allows(tool))
            || job.request.mounts.len() != 1
            || spec
                .execution
                .workspace
                .project_root
                .as_ref()
                .is_none_or(|project| {
                    job.request
                        .mounts
                        .iter()
                        .any(|mount| !safe_mount_paths(Path::new(project), mount))
                })
            || (spec.operation == JobOperation::Read
                && job.request.mounts.iter().any(|mount| !mount.read_only))
            || candidate_rejection(descriptor, &job.authority, &job.request).is_some()
            || selection.resources.memory_mb.is_none_or(|value| {
                value == 0 || value > config.max_memory_mb || value < config.tmpfs_mb
            })
            || selection
                .resources
                .processes
                .is_none_or(|value| value == 0 || value > config.max_processes)
            || spec.timeout_ms == 0
            || spec.timeout_ms > selection.resources.timeout_ms
            || spec.timeout_ms > config.max_timeout_ms
            || spec.command.is_empty()
            || !clean_absolute(Path::new(&spec.command[0]))
            || spec.command.iter().any(|arg| arg.contains('\0'))
            || spec
                .command
                .iter()
                .fold(0usize, |n, arg| n.saturating_add(arg.len()))
                > MAX_JOB_LOG_BYTES
            || spec.artifacts.len() > MAX_JOB_ARTIFACTS
        {
            return Err(
                "容器启动必须匹配已准备的完整选择、明确身份、断网和已授权硬资源交集".into(),
            );
        }
        Ok(())
    }

    fn binding_evidence(spec: &JobSpec) -> JobEvidence {
        JobEvidence {
            backend_id: spec.backend_id.clone(),
            root_execution_id: spec.execution.root_execution_id.clone(),
            execution_id: spec.execution.execution_id.clone(),
            evidence_session_id: spec.execution.evidence_session_id.clone(),
            parent_execution_id: spec.execution.parent_execution_id.clone(),
            session_id: spec.execution.session_id.clone(),
            project_id: spec.project_id.clone(),
            project_root: spec.execution.workspace.project_root.clone(),
            artifacts: Vec::new(),
            logs: Vec::new(),
        }
    }

    fn bounded_command(spec: &JobSpec) -> Vec<String> {
        let mut command = vec![
            DEADLINE_PROGRAM.into(),
            "--signal=KILL".into(),
            "--kill-after=1s".into(),
            "--".into(),
            format!("{}.{:03}s", spec.timeout_ms / 1000, spec.timeout_ms % 1000),
        ];
        command.extend(spec.command.iter().cloned());
        command
    }

    fn scope_labels(
        owner: &str,
        job_id: &str,
        spec: &JobSpec,
        binding: &ContainerRuntimeBinding,
        registration: Option<&str>,
    ) -> Result<BTreeMap<String, String>, String> {
        let evidence = binding_evidence(spec);
        let digest = |value: &str| format!("{:x}", Sha256::digest(value.as_bytes()));
        let scope = serde_json::to_vec(&evidence).map_err(|_| "容器归属摘要不可编码")?;
        let mut labels = BTreeMap::new();
        for (key, value) in [
            ("owner", owner.to_string()),
            ("host", binding.config().host_nonce.clone()),
            ("backend", spec.backend_id.clone()),
            ("job", job_id.to_string()),
            ("policy", binding.policy_sha256().to_string()),
            ("scope", format!("{:x}", Sha256::digest(scope))),
            ("root", digest(&evidence.root_execution_id)),
            ("execution", digest(&evidence.execution_id)),
            (
                "parent",
                digest(evidence.parent_execution_id.as_deref().unwrap_or("")),
            ),
            ("session", digest(&evidence.session_id)),
            ("evidence", digest(&evidence.evidence_session_id)),
            (
                "project",
                digest(evidence.project_id.as_deref().unwrap_or("")),
            ),
            (
                "workspace",
                digest(evidence.project_root.as_deref().unwrap_or("")),
            ),
            ("operation", digest(&spec.operation_id)),
            (
                "registration",
                digest(registration.unwrap_or("fixture-only-unregistered")),
            ),
        ] {
            labels.insert(format!("{LABEL_PREFIX}{key}"), value);
        }
        Ok(labels)
    }

    struct WorkspaceClaim {
        owner: String,
        job: String,
        path: PathBuf,
    }

    fn workspace_claims() -> &'static parking_lot::Mutex<BTreeMap<(u64, u64), WorkspaceClaim>> {
        static CLAIMS: std::sync::OnceLock<
            parking_lot::Mutex<BTreeMap<(u64, u64), WorkspaceClaim>>,
        > = std::sync::OnceLock::new();
        CLAIMS.get_or_init(|| parking_lot::Mutex::new(BTreeMap::new()))
    }

    fn hex_groups(value: &str) -> Vec<&str> {
        // lossless、固定已验证 hex，不是任意正文脱敏豁免。每组16字节避免上层
        // 通用日志 redactor 把32/64位 ID 与 sha256 当作凭据抹掉，仍可精确拼回。
        value
            .as_bytes()
            .chunks(16)
            .filter_map(|chunk| std::str::from_utf8(chunk).ok())
            .collect()
    }

    struct LaunchPlan {
        name: String,
        labels: BTreeMap<String, String>,
        image: String,
        image_id: Option<String>,
        platform: String,
        user: String,
        memory: u64,
        pids: u32,
        tmpfs: String,
        source: String,
        read_only: bool,
        command: Vec<String>,
    }

    impl LaunchPlan {
        fn create_args(&self) -> Vec<String> {
            let mut args: Vec<String> = [
                "create",
                "--pull=never",
                "--network=none",
                "--read-only",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges=true",
                "--restart=no",
                "--ipc=none",
                "--cgroupns=private",
                "--no-healthcheck",
                "--stop-timeout=1",
                "--log-driver=json-file",
                "--log-opt=max-size=64k",
                "--log-opt=max-file=1",
                "--ulimit=core=0:0",
                "--ulimit=nofile=256:256",
                "--hostname=exm-job",
                "--env=HOME=/tmp",
                "--workdir=/workspace",
            ]
            .into_iter()
            .map(str::to_string)
            .collect();
            for (flag, value) in [
                ("--name", self.name.clone()), ("--platform", self.platform.clone()),
                ("--user", self.user.clone()), ("--memory", self.memory.to_string()),
                ("--memory-swap", self.memory.to_string()), ("--pids-limit", self.pids.to_string()),
                ("--tmpfs", format!("/tmp:{}", self.tmpfs)),
                ("--mount", format!("type=bind,src={},dst={WORKSPACE_TARGET}{},bind-propagation=rprivate,bind-recursive=disabled",
                    self.source, if self.read_only { ",readonly" } else { "" })),
                ("--entrypoint", self.command[0].clone()),
            ] { args.extend([flag.to_string(), value]); }
            for (key, value) in &self.labels {
                args.extend(["--label".to_string(), format!("{key}={value}")]);
            }
            args.extend(["--".to_string(), self.image.clone()]);
            args.extend(self.command[1..].iter().cloned());
            args
        }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct ImageInspect {
        #[serde(rename = "Id")]
        id: String,
        repo_digests: Vec<String>,
        #[serde(rename = "Os")]
        os: String,
        architecture: String,
        config: ImageConfig,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct ImageConfig {
        volumes: Option<BTreeMap<String, serde_json::Value>>,
    }

    fn parse_image(bytes: &[u8], plan: &LaunchPlan) -> Result<String, String> {
        let image: ImageInspect =
            serde_json::from_slice(bytes).map_err(|_| "本地镜像元数据不是完整有界协议")?;
        let arch = plan
            .platform
            .strip_prefix("linux/")
            .ok_or("固定镜像平台无效")?;
        if !image
            .id
            .strip_prefix("sha256:")
            .is_some_and(lowercase_digest)
            || !image.repo_digests.contains(&plan.image)
            || image.os != "linux"
            || image.architecture != arch
            || image
                .config
                .volumes
                .as_ref()
                .is_some_and(|volumes| !volumes.is_empty())
        {
            return Err(
                "本地镜像摘要/平台不符或声明了未经批准的隐式 VOLUME；不拉取、不换镜像".into(),
            );
        }
        Ok(image.id)
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct ContainerInspect {
        #[serde(rename = "Id")]
        id: String,
        name: String,
        image: String,
        config: InspectConfig,
        host_config: InspectHostConfig,
        mounts: Vec<InspectMount>,
        state: InspectState,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct InspectConfig {
        image: String,
        user: String,
        #[serde(deserialize_with = "unique_labels")]
        labels: BTreeMap<String, String>,
        entrypoint: Vec<String>,
        cmd: Option<Vec<String>>,
        working_dir: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct InspectHostConfig {
        network_mode: String,
        privileged: bool,
        readonly_rootfs: bool,
        cap_drop: Option<Vec<String>>,
        cap_add: Option<Vec<String>>,
        security_opt: Vec<String>,
        memory: u64,
        memory_swap: i64,
        pids_limit: i64,
        auto_remove: bool,
        binds: Option<Vec<String>>,
        tmpfs: BTreeMap<String, String>,
        // Docker 的 nil 设备列表编码为 null。字段仍必需，任何非空列表仍拒绝。
        #[serde(deserialize_with = "nullable_devices")]
        devices: Vec<serde_json::Value>,
        mounts: Vec<InspectConfiguredMount>,
        device_requests: Option<Vec<serde_json::Value>>,
        volumes_from: Option<Vec<String>>,
        pid_mode: String,
        ipc_mode: String,
        #[serde(rename = "UTSMode")]
        uts_mode: String,
        cgroupns_mode: String,
        port_bindings: Option<BTreeMap<String, serde_json::Value>>,
        restart_policy: RestartPolicy,
        log_config: LogConfig,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct InspectConfiguredMount {
        #[serde(rename = "Type")]
        kind: String,
        source: String,
        target: String,
        // Docker mount.Mount 以 omitempty 省略 false，实际挂载的 RW 仍独立核对。
        #[serde(default)]
        read_only: bool,
        bind_options: InspectBindOptions,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct InspectBindOptions {
        propagation: String,
        non_recursive: bool,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct RestartPolicy {
        name: String,
        maximum_retry_count: u32,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct LogConfig {
        #[serde(rename = "Type")]
        kind: String,
        config: BTreeMap<String, String>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct InspectMount {
        #[serde(rename = "Type")]
        kind: String,
        source: String,
        destination: String,
        #[serde(rename = "RW")]
        rw: bool,
        propagation: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct InspectState {
        status: String,
        running: bool,
        paused: bool,
        restarting: bool,
        dead: bool,
        exit_code: i32,
        error: String,
        #[serde(rename = "OOMKilled")]
        oom_killed: bool,
        started_at: String,
        finished_at: String,
    }

    fn nullable_devices<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<serde_json::Value>, D::Error> {
        Option::<Vec<serde_json::Value>>::deserialize(deserializer).map(Option::unwrap_or_default)
    }

    fn unique_labels<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, String>, D::Error> {
        struct Labels;
        impl<'de> serde::de::Visitor<'de> for Labels {
            type Value = BTreeMap<String, String>;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("unique owner labels")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut labels: BTreeMap<String, String> = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if labels.len() >= 128 || labels.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom(
                            "duplicate or excessive owner labels",
                        ));
                    }
                }
                Ok(labels)
            }
        }
        deserializer.deserialize_map(Labels)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Observation {
        Created,
        Running,
        Stopped(i32),
    }

    fn nonzero_timestamp(value: &str) -> bool {
        !value.starts_with("0001-") && chrono::DateTime::parse_from_rfc3339(value).is_ok()
    }

    fn parse_inspect(
        bytes: &[u8],
        plan: &LaunchPlan,
        expected_id: Option<&str>,
    ) -> Result<(String, Observation), String> {
        let data: ContainerInspect =
            serde_json::from_slice(bytes).map_err(|_| "容器 inspect 响应不完整或有重复字段")?;
        let host = &data.host_config;
        let security = host.security_opt.as_slice();
        let expected_log: BTreeMap<String, String> = [
            ("max-size".into(), "64k".into()),
            ("max-file".into(), "1".into()),
        ]
        .into_iter()
        .collect();
        let labels_ok = plan
            .labels
            .iter()
            .all(|(key, value)| data.config.labels.get(key) == Some(value))
            && data
                .config
                .labels
                .keys()
                .filter(|key| key.starts_with(LABEL_PREFIX))
                .count()
                == plan.labels.len();
        let mount_ok = data
            .mounts
            .iter()
            .filter(|mount| mount.kind == "bind")
            .count()
            == 1
            && data.mounts.iter().all(|mount| match mount.kind.as_str() {
                "bind" => {
                    mount.source == plan.source
                        && mount.destination == WORKSPACE_TARGET
                        && mount.rw != plan.read_only
                        && mount.propagation == "rprivate"
                }
                "tmpfs" => mount.source.is_empty() && mount.destination == "/tmp" && mount.rw,
                _ => false,
            })
            && data.mounts.len() <= 2;
        let configured_mount_ok = matches!(host.mounts.as_slice(), [mount] if mount.kind == "bind"
            && mount.source == plan.source
            && mount.target == WORKSPACE_TARGET && mount.read_only == plan.read_only
            && mount.bind_options.propagation == "rprivate" && mount.bind_options.non_recursive);
        if !lowercase_digest(&data.id)
            || expected_id.is_some_and(|id| id != data.id)
            || data.name != format!("/{}", plan.name)
            || !labels_ok
            || plan.image_id.as_deref() != Some(data.image.as_str())
            || data.config.image != plan.image
            || data.config.user != plan.user
            || data.config.entrypoint.as_slice() != &plan.command[..1]
            || data.config.cmd.as_deref().unwrap_or(&[]) != &plan.command[1..]
            || data.config.working_dir != WORKSPACE_TARGET
            || !mount_ok
            || !configured_mount_ok
            || host.network_mode != "none"
            || host.privileged
            || !host.readonly_rootfs
            || !matches!(host.cap_drop.as_deref(), Some([cap]) if cap == "ALL")
            || host
                .cap_add
                .as_ref()
                .is_some_and(|values| !values.is_empty())
            || !matches!(security, [value] if matches!(value.as_str(), "no-new-privileges" | "no-new-privileges=true" | "no-new-privileges:true"))
            || host.memory != plan.memory
            || host.memory_swap != plan.memory as i64
            || host.pids_limit != i64::from(plan.pids)
            || host.auto_remove
            || host.binds.as_ref().is_some_and(|values| !values.is_empty())
            || host.tmpfs.len() != 1
            || host.tmpfs.get("/tmp") != Some(&plan.tmpfs)
            || !host.devices.is_empty()
            || host
                .device_requests
                .as_ref()
                .is_some_and(|values| !values.is_empty())
            || host
                .volumes_from
                .as_ref()
                .is_some_and(|values| !values.is_empty())
            || !host.pid_mode.is_empty()
            || host.ipc_mode != "none"
            || !host.uts_mode.is_empty()
            || host.cgroupns_mode != "private"
            || host
                .port_bindings
                .as_ref()
                .is_some_and(|ports| !ports.is_empty())
            || host.restart_policy.name != "no"
            || host.restart_policy.maximum_retry_count != 0
            || host.log_config.kind != "json-file"
            || host.log_config.config != expected_log
        {
            return Err("容器完整 ID/owner/执行作用域/镜像/身份/挂载或强制隔离政策不匹配；保留未知，不控制其他容器".into());
        }
        let state = &data.state;
        let observation = if state.status == "created"
            && !state.running
            && !state.paused
            && !state.restarting
            && !state.dead
            && state.error.is_empty()
        {
            Observation::Created
        } else if state.status == "running"
            && state.running
            && !state.paused
            && !state.restarting
            && !state.dead
            && nonzero_timestamp(&state.started_at)
            && state.error.is_empty()
        {
            Observation::Running
        } else if state.status == "exited"
            && !state.running
            && !state.paused
            && !state.restarting
            && !state.dead
            && state.error.is_empty()
            && nonzero_timestamp(&state.started_at)
            && nonzero_timestamp(&state.finished_at)
            && (0..=255).contains(&state.exit_code)
            && !(state.oom_killed && state.exit_code == 0)
        {
            Observation::Stopped(state.exit_code)
        } else {
            return Err("容器状态不足以确认运行或真实退出；不以默认 exitCode=0 冒充成功".into());
        };
        Ok((data.id, observation))
    }

    fn parse_id(bytes: &[u8]) -> Result<String, String> {
        let raw = std::str::from_utf8(bytes).map_err(|_| "容器 ID 不是 UTF-8")?;
        let id = raw.strip_suffix('\n').unwrap_or(raw);
        if !lowercase_digest(id) {
            return Err("容器回执必须为单一完整 64 位 ID".into());
        }
        Ok(id.to_string())
    }

    struct CliReply {
        success: bool,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    }

    /// Child 与输出都保存在原作业内。future 被丢弃后下次只能先收束原 Child，
    /// 不能重发原命令，也不因一个 kill 请求已发送便释放所有权。
    struct RuntimeProcess {
        child: tokio::process::Child,
        pgid: Option<libc::pid_t>,
        stdout: Option<tokio::process::ChildStdout>,
        stderr: Option<tokio::process::ChildStderr>,
        out: Vec<u8>,
        err: Vec<u8>,
        signals: Arc<parking_lot::Mutex<Option<libc::pid_t>>>,
        cleanup_failed: Arc<AtomicBool>,
        control_expired: Arc<AtomicBool>,
        output_bytes: Arc<std::sync::atomic::AtomicUsize>,
        deadline_task: Option<tokio::task::JoinHandle<()>>,
    }

    fn leader_exited(pid: libc::pid_t) -> Result<bool, String> {
        if pid <= 0 {
            return Err("原容器 CLI 进程组身份无效".into());
        }
        // SAFETY: waitid 只观察本 holder 尚未 wait 的原 child，不回收/复用其 PID。
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result != 0 {
            return Err("原容器 CLI child 身份不可确认，禁止按旧 PID 发信号".into());
        }
        Ok(unsafe { info.si_pid() } == pid)
    }

    async fn observe_leader(pid: libc::pid_t) -> Result<(), String> {
        let mut changed = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
            .map_err(|_| "容器 CLI 信号订阅失败")?;
        loop {
            if leader_exited(pid)? {
                return Ok(());
            }
            changed.recv().await.ok_or("容器 CLI 信号通道已关闭")?;
        }
    }

    fn signal_original_group(
        signals: &parking_lot::Mutex<Option<libc::pid_t>>,
        failed: &AtomicBool,
    ) -> Result<(), String> {
        let mut right = signals.lock();
        let Some(pid) = right.take() else {
            return if failed.load(Ordering::Acquire) {
                Err("原 CLI 进程组清理未知，保留 holder".into())
            } else {
                Ok(())
            };
        };
        if leader_exited(pid).is_err() {
            failed.store(true, Ordering::Release);
            return Err("原 CLI child 不可确认，不按旧 PID 发信号".into());
        }
        // SAFETY: 信号权与 wait 互斥；原 child 尚未回收，PID 不会复用。
        let result = unsafe { libc::kill(-pid, libc::SIGKILL) };
        if result != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            failed.store(true, Ordering::Release);
            return Err("原容器 CLI 进程组无法确认停止".into());
        }
        Ok(())
    }

    async fn read_bounded(
        pipe: &mut Option<impl AsyncRead + Unpin>,
        output: &mut Vec<u8>,
        total: &std::sync::atomic::AtomicUsize,
        limit: usize,
    ) -> Result<(), String> {
        let Some(pipe) = pipe else {
            return Ok(());
        };
        let mut chunk = [0u8; 4096];
        loop {
            let count = pipe
                .read(&mut chunk)
                .await
                .map_err(|_| "容器 CLI 输出中断")?;
            if count == 0 {
                return Ok(());
            }
            if total
                .fetch_add(count, Ordering::AcqRel)
                .saturating_add(count)
                > limit
            {
                return Err("容器 CLI 双管道总输出超过字节上限".into());
            }
            output.extend_from_slice(&chunk[..count]);
        }
    }

    impl RuntimeProcess {
        fn spawn(
            pins: &HostPins,
            config: &ContainerRuntimeConfig,
            args: &[String],
            bound: Duration,
        ) -> Result<Self, String> {
            let mut command = tokio::process::Command::new(proc_path(&pins.executable));
            command
                .args([
                    "--config",
                    &proc_path(&pins.client_dir),
                    "--host",
                    &format!("unix://{}", config.daemon_socket.display()),
                ])
                .args(args)
                .env_clear()
                .env("HOME", "/nonexistent-exm-container-client")
                .env("PATH", "/nonexistent-exm-container-client")
                .env("LANG", "C")
                .env("LC_ALL", "C")
                .current_dir("/")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .kill_on_drop(false);
            let mut child = command
                .spawn()
                .map_err(|_| "固定容器 CLI 启动失败；未假定零副作用")?;
            let pgid = child.id().ok_or("容器 CLI 未提供原 child 身份")? as libc::pid_t;
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let signals = Arc::new(parking_lot::Mutex::new(Some(pgid)));
            let cleanup_failed = Arc::new(AtomicBool::new(false));
            let control_expired = Arc::new(AtomicBool::new(false));
            let deadline_signals = signals.clone();
            let deadline_failed = cleanup_failed.clone();
            let deadline_expired = control_expired.clone();
            let deadline_task = tokio::spawn(async move {
                tokio::time::sleep(bound).await;
                deadline_expired.store(true, Ordering::Release);
                let _ = signal_original_group(&deadline_signals, &deadline_failed);
            });
            Ok(Self {
                child,
                pgid: Some(pgid),
                stdout,
                stderr,
                out: Vec::new(),
                err: Vec::new(),
                signals,
                cleanup_failed,
                control_expired,
                output_bytes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                deadline_task: Some(deadline_task),
            })
        }

        fn stop_group(&mut self) -> Result<(), String> {
            self.pgid = None;
            if let Some(task) = self.deadline_task.take() {
                task.abort();
            }
            signal_original_group(&self.signals, &self.cleanup_failed)
        }

        async fn settle(&mut self) -> Result<(), String> {
            self.stop_group()?;
            if self.cleanup_failed.load(Ordering::Acquire) {
                return Err("原 CLI 进程组清理未知，保留 holder，不释放或按旧 PID 重试".into());
            }
            tokio::time::timeout(Duration::from_millis(200), self.child.wait())
                .await
                .map_err(|_| "原容器 CLI 回收超时，保留原 child")?
                .map_err(|_| "原容器 CLI 无法回收，保留原 child")?;
            self.stdout = None;
            self.stderr = None;
            Ok(())
        }

        async fn communicate(&mut self, limit: usize, bound: Duration) -> Result<CliReply, String> {
            let pid = self.pgid.ok_or("原 CLI 已进入回收，不重发命令")?;
            let pipes = async {
                tokio::try_join!(
                    read_bounded(&mut self.stdout, &mut self.out, &self.output_bytes, limit),
                    read_bounded(&mut self.stderr, &mut self.err, &self.output_bytes, limit)
                )?;
                Ok::<(), String>(())
            };
            let observed = tokio::time::timeout(bound, async {
                tokio::try_join!(observe_leader(pid), pipes)?;
                Ok::<(), String>(())
            })
            .await
            .map_err(|_| "容器 CLI 控制期限耗尽")?;
            observed?;
            self.stop_group()?;
            let status = tokio::time::timeout(Duration::from_millis(200), self.child.wait())
                .await
                .map_err(|_| "容器 CLI 退出后回收超时")?
                .map_err(|_| "容器 CLI 退出无法确认")?;
            self.stdout = None;
            self.stderr = None;
            if self.control_expired.load(Ordering::Acquire) {
                return Err("原 CLI 有界控制期限已耗尽，输出不是确认回执".into());
            }
            if self.out.len().saturating_add(self.err.len()) > limit {
                return Err("容器 CLI 双管道总输出超限".into());
            }
            Ok(CliReply {
                success: status.success(),
                stdout: std::mem::take(&mut self.out),
                stderr: std::mem::take(&mut self.err),
            })
        }
    }

    impl Drop for RuntimeProcess {
        fn drop(&mut self) {
            // 无 wait、无 spawn、无 rm；Tokio Child 保留自己的 OS 收尸机制。
            let _ = self.stop_group();
        }
    }

    struct AttemptGuard {
        unknown: Arc<AtomicBool>,
        complete: bool,
    }
    impl Drop for AttemptGuard {
        fn drop(&mut self) {
            if !self.complete {
                self.unknown.store(true, Ordering::Release);
            }
        }
    }

    #[derive(Clone)]
    struct ArtifactBytes {
        digest: String,
        size: u64,
    }

    struct OwnedContainer {
        job_id: String,
        reference: String,
        fingerprint: String,
        plan: LaunchPlan,
        workspace: WorkspacePin,
        evidence: JobEvidence,
        registration_nonce: Option<String>,
        // 原登记本身持有launcher Arc；作业若再强持登记将形成
        // owner→record→registration→launcher→owner环，已回收holder永不释放。
        // 只弱借同一登记，不能从新nonce续签。未知清理仍由原retained owner负责。
        host_binding: Option<std::sync::Weak<BackendHostBinding>>,
        artifact_before: BTreeMap<String, Option<ArtifactBytes>>,
        container_id: Option<String>,
        create_attempted: bool,
        start_attempted: bool,
        handle_delivered: bool,
        removal_attempted: bool,
        stopped_code: Option<i32>,
        unknown: Arc<AtomicBool>,
        cancelled: bool,
        deadline: Instant,
        inflight: Option<RuntimeProcess>,
        outcome: Option<JobOutcome>,
        watchdog: Option<tokio::task::JoinHandle<()>>,
    }

    impl OwnedContainer {
        fn unknown(&self) -> bool {
            self.unknown.load(Ordering::Acquire)
        }
        fn mark_unknown(&self) {
            self.unknown.store(true, Ordering::Release);
        }
    }

    struct OwnedJobs {
        jobs: BTreeMap<String, Arc<ContainerRecord>>,
        operations: BTreeMap<(String, String), String>,
    }

    struct ContainerRecord {
        value: tokio::sync::Mutex<OwnedContainer>,
        unknown: Arc<AtomicBool>,
        reaped: AtomicBool,
        reference: String,
    }

    impl ContainerRecord {
        fn new(value: OwnedContainer) -> Self {
            Self {
                unknown: value.unknown.clone(),
                reference: value.reference.clone(),
                value: tokio::sync::Mutex::new(value),
                reaped: AtomicBool::new(false),
            }
        }

        async fn lock(&self) -> tokio::sync::MutexGuard<'_, OwnedContainer> {
            self.value.lock().await
        }
    }

    // 部分初始化/未知作业在 launcher Drop 后仍留在原 holder 的隔离区；这不是可
    // 读取的恢复接口，更不会由新 launcher 接管。只有原 holder 显式 reap 才释放。
    fn retained_owners() -> &'static parking_lot::Mutex<BTreeMap<String, Arc<ContainerOwner>>> {
        static OWNERS: std::sync::OnceLock<
            parking_lot::Mutex<BTreeMap<String, Arc<ContainerOwner>>>,
        > = std::sync::OnceLock::new();
        OWNERS.get_or_init(|| parking_lot::Mutex::new(BTreeMap::new()))
    }

    enum RuntimeDriver {
        Pinned(Box<HostPins>),
        #[cfg(test)]
        Fixture(Arc<dyn FixtureRuntime>),
    }

    #[cfg(test)]
    #[async_trait::async_trait]
    trait FixtureRuntime: Send + Sync {
        async fn call(&self, args: &[String]) -> Result<CliReply, String>;
    }

    struct ContainerOwner {
        descriptor: ExecutionBackendDescriptor,
        binding: ContainerRuntimeBinding,
        verification: Arc<dyn ContainerBackendVerification>,
        owner_nonce: String,
        driver: RuntimeDriver,
        jobs: parking_lot::Mutex<OwnedJobs>,
        abandoned: AtomicBool,
    }

    /// 非 Clone、不可序列化；句柄归属只能留在这一 holder 内。
    pub struct ContainerBackendLauncher {
        owner: Arc<ContainerOwner>,
    }

    impl Drop for ContainerBackendLauncher {
        fn drop(&mut self) {
            self.owner.abandoned.store(true, Ordering::Release);
            if let Some(jobs) = self.owner.jobs.try_lock() {
                for record in jobs.jobs.values() {
                    if !record.reaped.load(Ordering::Acquire) {
                        record.unknown.store(true, Ordering::Release);
                    }
                }
            }
            // 原 owner 已在准入前进入隔离区；这里不等待、不 spawn、不 rm。
        }
    }

    impl ContainerBackendLauncher {
        /// 纯描述目录：不查路径、不启动 runtime，永远不是 Ready。
        pub fn unverified_descriptor(
            config: &ContainerRuntimeConfig,
        ) -> Result<ExecutionBackendDescriptor, String> {
            descriptor_for(
                config,
                BackendReadiness::Unverified {
                    detail: "尚无当前宿主独立隔离验证 lease；runtime/image 存在不等于已验证".into(),
                },
            )
        }

        /// 只允许 Core/registration 宿主代码装配，不能从模型/JSON/自报 Ready 调用。
        #[allow(
            dead_code,
            reason = "Reserved for independently verified host registration, which is not mounted by default."
        )]
        pub(crate) async fn verified(
            config: ContainerRuntimeConfig,
            verification: Arc<dyn ContainerBackendVerification>,
        ) -> Result<Self, String> {
            let policy_sha256 = policy_digest(&config)?;
            let descriptor = descriptor_for(&config, BackendReadiness::Ready)?;
            let binding = ContainerRuntimeBinding {
                config,
                policy_sha256,
            };
            verification
                .check_current(&descriptor, &binding)
                .map_err(|_| "缺少当前宿主对完整容器政策的独立验证 lease")?;
            let pins = tokio::time::timeout(
                Duration::from_millis(binding.config.control_timeout_ms),
                HostPins::open(&binding.config),
            )
            .await
            .map_err(|_| "固定容器文件/socket 核验超时；未装配后端")??;
            verification
                .check_current(&descriptor, &binding)
                .map_err(|_| "核验期间宿主容器登记已变化")?;
            Ok(Self {
                owner: Arc::new(ContainerOwner {
                    descriptor,
                    binding,
                    verification,
                    owner_nonce: format!("owner-{}", new_id()),
                    driver: RuntimeDriver::Pinned(Box::new(pins)),
                    jobs: parking_lot::Mutex::new(OwnedJobs {
                        jobs: BTreeMap::new(),
                        operations: BTreeMap::new(),
                    }),
                    abandoned: AtomicBool::new(false),
                }),
            })
        }

        pub fn descriptor(&self) -> &ExecutionBackendDescriptor {
            &self.owner.descriptor
        }
        pub fn runtime_binding(&self) -> &ContainerRuntimeBinding {
            &self.owner.binding
        }
    }

    impl ContainerOwner {
        fn execution_current(&self, record: &OwnedContainer) -> Result<(), String> {
            self.current()?;
            match &record.host_binding {
                Some(binding) => match binding.upgrade() {
                    Some(binding) if binding.descriptor() == &self.descriptor => {
                        binding.check_original()
                    }
                    _ => Err("原容器宿主登记已释放，不能借新登记续执行/交付".into()),
                },
                None => {
                    #[cfg(test)]
                    {
                        Ok(())
                    } // 只限本模块内构造的离线/ignored fixture，不签生产证明。
                    #[cfg(not(test))]
                    {
                        Err(
                            "容器请求没有原宿主当前登记绑定，不借公开选择 DTO 绕过 Core 授权"
                                .into(),
                        )
                    }
                }
            }
        }

        fn retain(self: &Arc<Self>) -> Result<(), String> {
            let mut owners = retained_owners().lock();
            if !owners.contains_key(&self.owner_nonce) && owners.len() >= 64 {
                return Err("容器原 holder 隔离区已满，不删除未知 owner 腾出空间".into());
            }
            owners
                .entry(self.owner_nonce.clone())
                .or_insert_with(|| self.clone());
            Ok(())
        }

        fn release_if_reaped(&self) {
            let records = self.jobs.lock();
            if records
                .jobs
                .values()
                .any(|record| !record.reaped.load(Ordering::Acquire))
            {
                return;
            }
            retained_owners().lock().remove(&self.owner_nonce);
        }

        fn current(&self) -> Result<(), String> {
            self.verification
                .check_current(&self.descriptor, &self.binding)
                .map_err(|_| "当前宿主容器验证 lease 已失效；不换宿主、补签或重发".into())
        }

        fn record(
            &self,
            handle: &BackendJobHandle,
            recovery: bool,
        ) -> Result<Arc<ContainerRecord>, String> {
            if handle.backend_id != self.descriptor.id {
                return Err("容器句柄后端不匹配".into());
            }
            let record = self
                .jobs
                .lock()
                .jobs
                .get(&handle.job_id)
                .cloned()
                .ok_or("原容器 holder 不持有此作业；不按名字接管")?;
            // 无效/猜测句柄连原作业的 unknown 屏障也不能改变。
            if handle.reference != record.reference
                && !(recovery && handle.reference == handle.job_id)
            {
                return Err(
                    "句柄不属于原不透明容器绑定；临时键只能清理原 holder 中的同一作业".into(),
                );
            }
            Ok(record)
        }

        fn check_handle(
            &self,
            record: &OwnedContainer,
            handle: &BackendJobHandle,
            recovery: bool,
        ) -> Result<(), String> {
            if record.job_id != handle.job_id
                || (handle.reference != record.reference
                    && !(recovery && handle.reference == record.job_id))
            {
                return Err("容器句柄不属于原 holder/不透明作业绑定".into());
            }
            Ok(())
        }

        fn checks_execution_authority(args: &[String]) -> bool {
            matches!(
                args.first().map(String::as_str),
                Some("image" | "create" | "start" | "logs")
            )
        }

        async fn call(
            &self,
            record: &mut OwnedContainer,
            args: Vec<String>,
            limit: usize,
        ) -> Result<CliReply, String> {
            let mut attempt = AttemptGuard {
                unknown: record.unknown.clone(),
                complete: false,
            };
            if self.abandoned.load(Ordering::Acquire) {
                record.mark_unknown();
            }
            if let Some(process) = &mut record.inflight {
                record.unknown.store(true, Ordering::Release);
                process.settle().await?;
                record.inflight = None;
                return Err("前一次 CLI future 未完整交付；已收束原 child，不重发原命令".into());
            }
            let bound = Duration::from_millis(self.binding.config.control_timeout_ms);
            // 执行/交付权失效不能撤销原holder的止损回收职责。清理仍逐次核对原
            // runtime/socket pin、完整容器ID/owner标签；不从验证失败改选新宿主。
            let execution_call = Self::checks_execution_authority(&args);
            if execution_call {
                self.execution_current(record)?;
            }
            let reply = match &self.driver {
                RuntimeDriver::Pinned(pins) => {
                    tokio::time::timeout(bound, pins.check(&self.binding.config))
                        .await
                        .map_err(|_| "固定 runtime/socket 复核超时")??;
                    if execution_call {
                        self.execution_current(record)?;
                    }
                    record.inflight = Some(RuntimeProcess::spawn(
                        pins,
                        &self.binding.config,
                        &args,
                        bound,
                    )?);
                    let result = record
                        .inflight
                        .as_mut()
                        .ok_or("原 CLI owner 丢失")?
                        .communicate(limit, bound)
                        .await;
                    match result {
                        Ok(reply) => {
                            record.inflight = None;
                            reply
                        }
                        Err(error) => {
                            if record
                                .inflight
                                .as_mut()
                                .ok_or("原 CLI owner 丢失")?
                                .settle()
                                .await
                                .is_ok()
                            {
                                record.inflight = None;
                            }
                            return Err(error);
                        }
                    }
                }
                #[cfg(test)]
                RuntimeDriver::Fixture(runtime) => tokio::time::timeout(bound, runtime.call(&args))
                    .await
                    .map_err(|_| "故障夹具响应超时")??,
            };
            if reply.stdout.len().saturating_add(reply.stderr.len()) > limit {
                return Err("容器 CLI 响应超过字节上限".into());
            }
            if execution_call {
                self.execution_current(record)?;
            }
            if !reply.success {
                return Err(
                    "容器 CLI 返回失败；正文/环境/凭据不进入错误回执，真实结果待核验".into(),
                );
            }
            attempt.complete = true;
            Ok(reply)
        }

        async fn inspect(&self, record: &mut OwnedContainer) -> Result<Observation, String> {
            let target = record
                .container_id
                .clone()
                .unwrap_or_else(|| record.plan.name.clone());
            if record.container_id.is_none() && !record.create_attempted {
                return Err("原作业尚未尝试 create，不能按名字接管容器".into());
            }
            let reply = self
                .call(
                    record,
                    vec![
                        "container".into(),
                        "inspect".into(),
                        "--format".into(),
                        INSPECT_FORMAT.into(),
                        "--".into(),
                        target,
                    ],
                    CLI_OUTPUT_LIMIT,
                )
                .await?;
            let parsed = parse_inspect(&reply.stdout, &record.plan, record.container_id.as_deref());
            match parsed {
                Ok((id, observation)) => {
                    record.container_id = Some(id);
                    Ok(observation)
                }
                Err(error) => {
                    record.mark_unknown();
                    Err(error)
                }
            }
        }

        async fn cancel_record(&self, record: &mut OwnedContainer) -> Result<(), String> {
            record.cancelled = true;
            if record.outcome.is_some() {
                return Ok(());
            }
            if !record.create_attempted && record.inflight.is_none() {
                return Ok(());
            }
            let observation = self.inspect(record).await?;
            match observation {
                Observation::Stopped(code) => {
                    record.stopped_code = Some(code);
                    Ok(())
                }
                Observation::Created => {
                    // 尚未启动不是退出成功，允许保留后续显式 reap，但不返回“已停止”。
                    record.mark_unknown();
                    Err("容器仅处于 created；未确认真实启动/退出，保留原身份待回收".into())
                }
                Observation::Running => {
                    let id = record.container_id.clone().ok_or("没有完整原容器 ID")?;
                    let _ = self
                        .call(
                            record,
                            vec!["kill".into(), "--signal=KILL".into(), "--".into(), id],
                            CLI_OUTPUT_LIMIT,
                        )
                        .await;
                    match self.inspect(record).await? {
                        Observation::Stopped(code) => {
                            record.stopped_code = Some(code);
                            Ok(())
                        }
                        _ => {
                            record.mark_unknown();
                            Err("取消请求已发送但 inspect 尚未确认原容器停止".into())
                        }
                    }
                }
            }
        }
    }

    fn artifact_relative<'a>(workspace: &WorkspacePin, path: &'a str) -> Result<&'a Path, String> {
        let path = Path::new(path);
        if !clean_absolute(path) || path == workspace.path || !path.starts_with(&workspace.path) {
            return Err("容器产物必须是原批准工作区内的明确常规文件".into());
        }
        path.strip_prefix(&workspace.path)
            .map_err(|_| "容器产物不属于原工作区".into())
    }

    async fn artifact_bytes(
        workspace: &WorkspacePin,
        path: &str,
    ) -> Result<Option<ArtifactBytes>, String> {
        let relative = artifact_relative(workspace, path)?;
        let directory = workspace.directory.held()?;
        let relative =
            CString::new(relative.as_os_str().as_encoded_bytes()).map_err(|_| "产物路径含 NUL")?;
        #[repr(C)]
        struct OpenHow {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        let how = OpenHow {
            flags: (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK) as u64,
            mode: 0,
            // RESOLVE_NO_XDEV | NO_MAGICLINKS | NO_SYMLINKS | BENEATH。
            resolve: 0x01 | 0x02 | 0x04 | 0x08,
        };
        // SAFETY: fd 属于原目录 holder，CString 和 open_how 在 syscall 期间有效。
        // 内核不支持 openat2 时明确拒绝，绝不降级为可穿越链接的普通 open。
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                directory.as_raw_fd(),
                relative.as_ptr(),
                &how as *const OpenHow,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
                return Ok(None);
            }
            return Err("产物无法在原目录 fd 下无链接/无跨挂载打开；不使用宿主路径兜底".into());
        }
        // SAFETY: 成功的 openat2 返回本次独占 fd，File 接管并负责关闭一次。
        let file = unsafe { File::from_raw_fd(fd as i32) };
        let meta = file.metadata().map_err(|_| "产物元数据不可读取")?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > ARTIFACT_FILE_LIMIT {
            return Err("产物不是有界独占常规文件".into());
        }
        let before = FileStamp::of(&meta);
        let mut file = tokio::fs::File::from_std(file);
        let mut hash = Sha256::new();
        let mut buf = [0u8; 8192];
        let mut size = 0u64;
        loop {
            let count = file.read(&mut buf).await.map_err(|_| "产物字节读取中断")?;
            if count == 0 {
                break;
            }
            size = size.saturating_add(count as u64);
            if size > ARTIFACT_FILE_LIMIT {
                return Err("产物读取超过大小边界".into());
            }
            hash.update(&buf[..count]);
        }
        if size != before.len
            || FileStamp::of(
                &file
                    .metadata()
                    .await
                    .map_err(|_| "产物最终元数据不可读取")?,
            ) != before
        {
            return Err("产物读取期间字节/身份变化，不签发混合证据".into());
        }
        Ok(Some(ArtifactBytes {
            digest: format!("{:x}", hash.finalize()),
            size,
        }))
    }

    fn append_log(logs: &mut Vec<String>, prefix: &str, raw: &str) {
        if logs.len() >= MAX_JOB_LOGS {
            return;
        }
        let used = logs
            .iter()
            .fold(0usize, |used, log| used.saturating_add(log.len()));
        let mut safe = format!("{prefix}{}", crate::tools::redact_str(raw));
        let mut end = safe.len().min(MAX_JOB_LOG_BYTES.saturating_sub(used));
        while !safe.is_char_boundary(end) {
            end -= 1;
        }
        safe.truncate(end);
        if !safe.is_empty() {
            logs.push(safe);
        }
    }

    impl ContainerOwner {
        async fn capture_evidence(
            &self,
            record: &mut OwnedContainer,
            code: i32,
        ) -> Result<JobOutcome, String> {
            self.execution_current(record)?;
            if record.unknown() || record.cancelled || Instant::now() >= record.deadline {
                return Ok(JobOutcome {
                    code: None,
                    artifacts: Vec::new(),
                    logs: Vec::new(),
                });
            }
            record.workspace.check().await?;
            let mut artifacts = Vec::new();
            let mut digest_rows = Vec::new();
            let mut total = 0u64;
            for (path, before) in &record.artifact_before {
                let bytes = artifact_bytes(&record.workspace, path)
                    .await?
                    .ok_or("请求的容器产物并未产生真实文件")?;
                if before.as_ref().is_some_and(|before| {
                    before.digest == bytes.digest && before.size == bytes.size
                }) {
                    return Err(
                        "预存文件字节没有变化，不把期望文件名或宿主旧文件当作容器新产物".into(),
                    );
                }
                total = total.saturating_add(bytes.size);
                if total > ARTIFACT_TOTAL_LIMIT {
                    return Err("容器产物实际总字节超过边界".into());
                }
                artifacts.push(path.clone());
                digest_rows.push(serde_json::json!({ "path": path, "sha256HexGroups": hex_groups(&bytes.digest), "bytes": bytes.size }));
            }
            let id = record.container_id.clone().ok_or("无法绑定原完整容器 ID")?;
            let output = self
                .call(
                    record,
                    vec![
                        "logs".into(),
                        "--timestamps".into(),
                        "--tail=128".into(),
                        "--".into(),
                        id.clone(),
                    ],
                    MAX_JOB_LOG_BYTES,
                )
                .await?;
            let mut logs = Vec::new();
            let mut evidence = record.evidence.clone();
            evidence.artifacts = artifacts.clone();
            let row = serde_json::json!({
                "containerIdHexGroups": hex_groups(&id), "jobId": record.job_id,
                "policySha256HexGroups": hex_groups(&self.binding.policy_sha256),
                "registrationNonce": record.registration_nonce,
                "binding": evidence, "artifactBytes": digest_rows, "exitCode": code,
                "source": "original_container_inspect_and_project_bytes",
            });
            let row = serde_json::to_string(&row).map_err(|_| "容器完整证据无法编码")?;
            if row.len() > MAX_JOB_LOG_BYTES {
                return Err("容器完整证据超过日志边界，不截断绑定证明".into());
            }
            // 此行只有宿主冻结的结构化绑定、路径和校验摘要；不含 runtime 正文、
            // argv、环境或凭据。固定 hex 以 lossless groups 保存，其他绑定仍经
            // 原脱敏链，不能让模型/runtime 输出伪造这种可信元数据行。
            let row = crate::tools::redact_str(&row);
            if row.len() > MAX_JOB_LOG_BYTES {
                return Err("脱敏后完整容器证据超限，不截断绑定".into());
            }
            logs.push(row);
            for (stream, bytes) in [("stdout", output.stdout), ("stderr", output.stderr)] {
                for line in String::from_utf8_lossy(&bytes).lines().take(128) {
                    append_log(&mut logs, &format!("container:{id} {stream}: "), line);
                }
            }
            record.workspace.check().await?;
            self.execution_current(record)?;
            if record.unknown() || record.cancelled || Instant::now() >= record.deadline {
                return Ok(JobOutcome {
                    code: None,
                    artifacts: Vec::new(),
                    logs: Vec::new(),
                });
            }
            Ok(JobOutcome {
                code: Some(code),
                artifacts,
                logs,
            })
        }

        async fn start_record(&self, record: &mut OwnedContainer) -> Result<(), String> {
            let mut guard = AttemptGuard {
                unknown: record.unknown.clone(),
                complete: false,
            };
            self.execution_current(record)?;
            if Instant::now() >= record.deadline || record.cancelled {
                return Err("原容器作业截止或已取消，未重放启动".into());
            }
            let image = record.plan.image.clone();
            let reply = self
                .call(
                    record,
                    vec![
                        "image".into(),
                        "inspect".into(),
                        "--format".into(),
                        INSPECT_FORMAT.into(),
                        "--".into(),
                        image,
                    ],
                    CLI_OUTPUT_LIMIT,
                )
                .await?;
            record.plan.image_id = Some(parse_image(&reply.stdout, &record.plan)?);
            record.workspace.check().await?;
            if Instant::now() >= record.deadline {
                return Err("镜像/工作区读取耗尽原截止，未 create".into());
            }
            record.create_attempted = true;
            let args = record.plan.create_args();
            let create = self.call(record, args, CLI_OUTPUT_LIMIT).await?;
            record.container_id = Some(parse_id(&create.stdout)?);
            if !matches!(self.inspect(record).await?, Observation::Created) {
                return Err("新容器不是原 created 身份，不启动既有容器".into());
            }
            record.workspace.check().await?;
            self.execution_current(record)?;
            if Instant::now() >= record.deadline || record.cancelled {
                return Err("create 后原截止/取消失效，不继续 start".into());
            }
            record.start_attempted = true;
            let id = record.container_id.clone().ok_or("原完整容器 ID 丢失")?;
            let start = self
                .call(
                    record,
                    vec!["start".into(), "--".into(), id.clone()],
                    CLI_OUTPUT_LIMIT,
                )
                .await?;
            if parse_id(&start.stdout)? != id {
                return Err("start 回执不是原完整容器 ID".into());
            }
            record.workspace.check().await?;
            // CLI 的 start 文本只是已提交；真实退出码始终由后续完整 inspect 判断。
            guard.complete = true;
            Ok(())
        }

        async fn reap_record(&self, record: &mut OwnedContainer) -> Result<JobOutcome, String> {
            // 只关闭新执行/证据交付，不阻止原handle停止/移除。失权后的真实退出
            // 即使为0也不能补签成功；原未知屏障和回收事实分别保留。
            if self.execution_current(record).is_err() {
                record.mark_unknown();
            }
            if let Some(outcome) = &record.outcome {
                return if record.unknown() || record.cancelled || Instant::now() >= record.deadline
                {
                    Ok(JobOutcome {
                        code: None,
                        artifacts: Vec::new(),
                        logs: Vec::new(),
                    })
                } else {
                    Ok(outcome.clone())
                };
            }
            let mut guard = AttemptGuard {
                unknown: record.unknown.clone(),
                complete: false,
            };
            if !record.create_attempted {
                if let Some(process) = &mut record.inflight {
                    process.settle().await?;
                    record.inflight = None;
                }
                let result = JobOutcome {
                    code: None,
                    artifacts: Vec::new(),
                    logs: Vec::new(),
                };
                record.outcome = Some(result.clone());
                guard.complete = true;
                return Ok(result);
            }
            let observation = self.inspect(record).await?;
            let code = match observation {
                Observation::Stopped(code) => {
                    record.stopped_code = Some(code);
                    Some(code)
                }
                Observation::Created if !record.start_attempted => {
                    record.mark_unknown();
                    None
                }
                Observation::Created | Observation::Running => {
                    record.mark_unknown();
                    return Err(
                        "原容器尚未核验真实停止；先对同一 holder 显式 cancel，不使用 rm --force"
                            .into(),
                    );
                }
            };
            // 已经尝试过 rm 的响应未知时，只能由新 inspect 的缺席协议独立确认；
            // 当前 CLI 未提供可信缺席证明，故不重发 rm、不凭错误文本认定已清理。
            if record.removal_attempted {
                return Err(
                    "原 rm 结果待外部核验；保留原 handle，不重发 rm 或据 not-found 文本补签".into(),
                );
            }
            let result = match code {
                Some(code) if !record.unknown() && !record.cancelled => {
                    self.capture_evidence(record, code).await?
                }
                _ => JobOutcome {
                    code: None,
                    artifacts: Vec::new(),
                    logs: Vec::new(),
                },
            };
            // 产物/日志读取后重查同一完整 ID、全部 owner label 及 stopped 状态。
            let final_observation = self.inspect(record).await?;
            if !matches!((code, final_observation), (Some(expected), Observation::Stopped(actual)) if expected == actual)
                && !(code.is_none()
                    && matches!(final_observation, Observation::Created)
                    && !record.start_attempted)
            {
                return Err("回收前原容器状态变化或退出码不一致，不删除/不签新终态".into());
            }
            let id = record.container_id.clone().ok_or("回收缺少原完整容器 ID")?;
            record.removal_attempted = true;
            let removal = self
                .call(
                    record,
                    vec!["rm".into(), "--".into(), id.clone()],
                    CLI_OUTPUT_LIMIT,
                )
                .await?;
            if parse_id(&removal.stdout)? != id {
                return Err("rm 未返回原完整容器 ID，保留未知 owner".into());
            }
            // rm是清理事实，不需要新执行权，但await期间失权仍禁止交付先前捕获的
            // 新成功/产物。保留已回收事实，不退款、不复发rm或倒改外部效果。
            if self.execution_current(record).is_err() {
                record.mark_unknown();
            }
            let result =
                if record.unknown() || record.cancelled || Instant::now() >= record.deadline {
                    JobOutcome {
                        code: None,
                        artifacts: Vec::new(),
                        logs: Vec::new(),
                    }
                } else {
                    result
                };
            record.outcome = Some(result.clone());
            if let Some(watchdog) = record.watchdog.take() {
                watchdog.abort();
            }
            guard.complete = true;
            Ok(result)
        }
    }

    #[async_trait::async_trait]
    impl BackendLauncher for ContainerBackendLauncher {
        fn backend_id(&self) -> &str {
            "container"
        }

        async fn start(&self, job: &PreparedJob, job_id: &str) -> Result<BackendJobHandle, String> {
            let started = Instant::now();
            if !valid_backend_id(job_id) {
                return Err("容器作业键非法".into());
            }
            validate_prepared(job, &self.owner.descriptor, &self.owner.binding)?;
            let deadline = started + Duration::from_millis(job.spec.timeout_ms);
            // 原 PreparedJob 只由选择层生成；可变路径在下方异步重查，不能在 launcher
            // future 中再次调用同步 canonicalize 的通用选择帮助函数阻塞取消线程。
            self.owner.current()?;
            match &job.host_binding {
                Some(binding) if binding.descriptor() == &self.owner.descriptor => {
                    binding.check_original()?;
                }
                #[cfg(test)]
                None => {}
                _ => return Err("原 PreparedJob 没有当前宿主容器登记，不允许直接启动".into()),
            }
            #[cfg(not(test))]
            if job
                .source_binding
                .as_ref()
                .is_none_or(|source| !lowercase_digest(source))
            {
                return Err(
                    "容器缺少原 supervisor 冻结来源，不接受注册描述符或裸选择 DTO 旁路".into(),
                );
            }
            let fingerprint = prepared_fingerprint(job, None)?;
            let prior = self.owner.jobs.lock().jobs.get(job_id).cloned();
            if let Some(prior) = prior {
                let record = tokio::time::timeout_at(deadline, prior.lock())
                    .await
                    .map_err(|_| "原容器启动记录锁等待超过请求截止，不重发")?;
                if record.fingerprint != fingerprint
                    || record.unknown()
                    || !record.start_attempted
                    || !record.handle_delivered
                    || record.outcome.is_some()
                    || Instant::now() >= record.deadline
                {
                    return Err("原容器启动已保留或参数冲突；不自动重发 create/start".into());
                }
                return Ok(BackendJobHandle {
                    job_id: job_id.into(),
                    backend_id: "container".into(),
                    reference: record.reference.clone(),
                });
            }
            let path_deadline = deadline.min(
                Instant::now()
                    + Duration::from_millis(self.owner.binding.config.control_timeout_ms),
            );
            let workspace =
                tokio::time::timeout_at(path_deadline, workspace_for(job, &self.owner.binding))
                    .await
                    .map_err(|_| "容器工作区有界核验超时，未调用 runtime")??;
            // 同一宿主进程不允许两个活动容器共享一个 RW 源，以免把邻作业字节
            // 归因给当前作业。宿主外部并发写的排他仍须独立隔离验收 owner 保证。
            let workspace_identity = (workspace.stamp.dev, workspace.stamp.ino);
            let workspace_path = workspace.path.clone();
            let mut before = BTreeMap::new();
            let mut total = 0u64;
            for path in &job.spec.artifacts {
                let path_deadline = deadline.min(
                    Instant::now()
                        + Duration::from_millis(self.owner.binding.config.control_timeout_ms),
                );
                let bytes =
                    tokio::time::timeout_at(path_deadline, artifact_bytes(&workspace, path))
                        .await
                        .map_err(|_| "原产物基线读取超时，未调用 runtime")??;
                total = total.saturating_add(bytes.as_ref().map_or(0, |value| value.size));
                if total > ARTIFACT_TOTAL_LIMIT || before.insert(path.clone(), bytes).is_some() {
                    return Err("产物基线重复或总字节超限，未启动容器".into());
                }
            }
            let config = self.owner.binding.config();
            let plan = LaunchPlan {
                name: format!("exm-{}", new_id()),
                labels: scope_labels(
                    &self.owner.owner_nonce,
                    job_id,
                    &job.spec,
                    &self.owner.binding,
                    job.host_binding.as_ref().map(|binding| binding.nonce()),
                )?,
                image: config.image.clone(),
                image_id: None,
                platform: config.platform.clone(),
                user: format!("{}:{}", config.uid, config.gid),
                memory: job
                    .selection
                    .resources
                    .memory_mb
                    .ok_or("缺少已授权内存硬限制")?
                    * 1024
                    * 1024,
                pids: job
                    .selection
                    .resources
                    .processes
                    .ok_or("缺少已授权 PID 硬限制")?,
                tmpfs: format!(
                    "rw,noexec,nosuid,nodev,size={},mode=1777",
                    config.tmpfs_mb * 1024 * 1024
                ),
                // Docker/runc 的 bind source 使用批准的规范路径。
                // holder fd 继续用于本地字节读取和前后目录身份核验，
                // 宿主 lease 同时保证没有外部路径替换或并发写入者。
                source: workspace.mount_source(),
                read_only: workspace.read_only,
                command: bounded_command(&job.spec),
            };
            let record = Arc::new(ContainerRecord::new(OwnedContainer {
                job_id: job_id.into(),
                reference: format!("container-ref-{}", new_id()),
                fingerprint,
                plan,
                workspace,
                evidence: binding_evidence(&job.spec),
                registration_nonce: job
                    .host_binding
                    .as_ref()
                    .map(|binding| binding.nonce().to_string()),
                host_binding: job.host_binding.as_ref().map(Arc::downgrade),
                artifact_before: before,
                container_id: None,
                create_attempted: false,
                start_attempted: false,
                handle_delivered: false,
                removal_attempted: false,
                stopped_code: None,
                unknown: Arc::new(AtomicBool::new(false)),
                cancelled: false,
                deadline,
                inflight: None,
                outcome: None,
                watchdog: None,
            }));
            {
                let mut owned = self.owner.jobs.lock();
                let operation = (
                    job.spec.execution.execution_id.clone(),
                    job.spec.operation_id.clone(),
                );
                if owned.jobs.len() >= 256
                    || owned.jobs.contains_key(job_id)
                    || owned.operations.contains_key(&operation)
                {
                    return Err("容器原动作/作业已准入或 holder 满额，不重放/不删除旧证据".into());
                }
                let mut claims = workspace_claims().lock();
                if claims.contains_key(&workspace_identity)
                    || claims.values().any(|claim| {
                        workspace_path.starts_with(&claim.path)
                            || claim.path.starts_with(&workspace_path)
                    })
                {
                    return Err("原容器工作区已有活动/未知 owner；不并发复用写源或移交证据".into());
                }
                self.owner.retain()?;
                claims.insert(
                    workspace_identity,
                    WorkspaceClaim {
                        owner: self.owner.owner_nonce.clone(),
                        job: job_id.into(),
                        path: workspace_path,
                    },
                );
                owned.operations.insert(operation, job_id.into());
                owned.jobs.insert(job_id.into(), record.clone());
            }
            let mut launch_guard = AttemptGuard {
                unknown: record.unknown.clone(),
                complete: false,
            };
            let mut entry = tokio::time::timeout_at(deadline, record.lock())
                .await
                .map_err(|_| "容器准入后的锁等待超时；保留原预留，不启动")?;
            let weak_owner = Arc::downgrade(&self.owner);
            let deadline_record = record.clone();
            entry.watchdog = Some(tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                if let Some(owner) = weak_owner.upgrade() {
                    let mut entry = deadline_record.lock().await;
                    if entry.outcome.is_none() {
                        entry.mark_unknown();
                        let _ = tokio::time::timeout(
                            Duration::from_millis(CONTROL_TOTAL_MS),
                            owner.cancel_record(&mut entry),
                        )
                        .await;
                    }
                }
            }));
            let result = tokio::time::timeout(
                deadline.saturating_duration_since(Instant::now()),
                self.owner.start_record(&mut entry),
            )
            .await;
            match result {
                Ok(Ok(())) => {
                    entry.handle_delivered = true;
                    launch_guard.complete = true;
                    Ok(BackendJobHandle {
                        job_id: job_id.into(),
                        backend_id: "container".into(),
                        reference: entry.reference.clone(),
                    })
                }
                Ok(Err(error)) => {
                    entry.mark_unknown();
                    Err(error)
                }
                Err(_) => {
                    entry.mark_unknown();
                    Err("容器启动超过原截止；保留原 owner/handle，不回退宿主".into())
                }
            }
        }

        async fn poll(&self, handle: &BackendJobHandle) -> BackendJobPoll {
            let result = async {
                let record = self.owner.record(handle, false)?;
                let mut guard = AttemptGuard {
                    unknown: record.unknown.clone(),
                    complete: false,
                };
                let deadline = Instant::now() + Duration::from_millis(CONTROL_TOTAL_MS);
                let mut entry = tokio::time::timeout_at(deadline, record.lock())
                    .await
                    .map_err(|_| "原容器作业锁等待超时")?;
                self.owner.check_handle(&entry, handle, false)?;
                self.owner.execution_current(&entry)?;
                if entry.unknown()
                    || entry.cancelled
                    || entry
                        .outcome
                        .as_ref()
                        .is_some_and(|outcome| outcome.code.is_none())
                {
                    return Err("原容器作业已有未知/取消屏障，不用迟到退出补签成功".into());
                }
                if Instant::now() >= entry.deadline {
                    return Err("原容器作业已截止，保留未知并由原 owner 请求取消".into());
                }
                if let Some(outcome) = &entry.outcome {
                    let code = outcome.code.ok_or("原容器回收没有可交付退出码")?;
                    guard.complete = true;
                    return Ok(BackendJobPoll::Exited {
                        code,
                        artifacts: outcome.artifacts.clone(),
                        logs: outcome.logs.clone(),
                    });
                }
                let poll = tokio::time::timeout_at(deadline, async {
                    let observation = self.owner.inspect(&mut entry).await?;
                    let poll = match observation {
                        Observation::Running if entry.start_attempted => BackendJobPoll::Running,
                        Observation::Stopped(code) if entry.start_attempted => {
                            entry.stopped_code = Some(code);
                            let evidence = self.owner.capture_evidence(&mut entry, code).await?;
                            if evidence.code.is_none() {
                                return Err(
                                    "容器结果取得前原截止/未知屏障失效，不交付迟到成功".into()
                                );
                            }
                            BackendJobPoll::Exited {
                                code,
                                artifacts: evidence.artifacts,
                                logs: evidence.logs,
                            }
                        }
                        _ => return Err("容器没有原启动对应的真实运行/退出证明".into()),
                    };
                    Ok::<_, String>(poll)
                })
                .await
                .map_err(|_| "容器状态/证据读取超过有界控制期限")??;
                guard.complete = true;
                Ok(poll)
            }
            .await;
            result.unwrap_or_else(|detail| BackendJobPoll::Disconnected { detail })
        }

        async fn cancel(&self, handle: &BackendJobHandle) -> Result<(), String> {
            let record = self.owner.record(handle, true)?;
            let mut guard = AttemptGuard {
                unknown: record.unknown.clone(),
                complete: false,
            };
            let deadline = Instant::now() + Duration::from_millis(CONTROL_TOTAL_MS);
            let mut entry = tokio::time::timeout_at(deadline, record.lock())
                .await
                .map_err(|_| "原容器作业锁等待超时")?;
            self.owner.check_handle(&entry, handle, true)?;
            // supervisor 可能在 start 已返回、opaque 回执尚未交付时被丢弃。
            // 原 job key 只允许保守清理，不变成证据读取权或成功续签。
            if handle.reference == handle.job_id {
                entry.mark_unknown();
            }
            tokio::time::timeout_at(deadline, self.owner.cancel_record(&mut entry))
                .await
                .map_err(|_| "原容器取消/停止核验超时")??;
            guard.complete = true;
            Ok(())
        }

        async fn reap(&self, handle: &BackendJobHandle) -> Result<JobOutcome, String> {
            let record = self.owner.record(handle, true)?;
            let mut guard = AttemptGuard {
                unknown: record.unknown.clone(),
                complete: false,
            };
            let deadline = Instant::now() + Duration::from_millis(CONTROL_TOTAL_MS);
            let (result, workspace_identity) = {
                let mut entry = tokio::time::timeout_at(deadline, record.lock())
                    .await
                    .map_err(|_| "原容器作业锁等待超时")?;
                self.owner.check_handle(&entry, handle, true)?;
                if handle.reference == handle.job_id {
                    entry.mark_unknown();
                }
                let result = tokio::time::timeout_at(deadline, self.owner.reap_record(&mut entry))
                    .await
                    .map_err(|_| "原容器显式回收超过有界期限")?;
                (
                    result,
                    (entry.workspace.stamp.dev, entry.workspace.stamp.ino),
                )
            };
            if result.is_ok() {
                if !record.reaped.swap(true, Ordering::AcqRel) {
                    let mut claims = workspace_claims().lock();
                    if claims.get(&workspace_identity).is_some_and(|claim| {
                        claim.owner == self.owner.owner_nonce && claim.job == handle.job_id
                    }) {
                        claims.remove(&workspace_identity);
                    }
                }
                guard.complete = true;
                self.owner.release_if_reaped();
            }
            result
        }
    }

    #[cfg(test)]
    mod tests {
        include!("container_tests.rs");
    }
}

#[cfg(not(target_os = "linux"))]
pub struct ContainerBackendLauncher {
    descriptor: ExecutionBackendDescriptor,
    binding: ContainerRuntimeBinding,
}

#[cfg(not(target_os = "linux"))]
impl ContainerBackendLauncher {
    pub fn unverified_descriptor(
        config: &ContainerRuntimeConfig,
    ) -> Result<ExecutionBackendDescriptor, String> {
        descriptor_for(
            config,
            BackendReadiness::Disabled {
                detail: "容器 launcher 仅支持经独立核验的 Linux 宿主".into(),
            },
        )
    }

    #[allow(
        dead_code,
        reason = "Reserved for independently verified host registration, which is not mounted by default."
    )]
    pub(crate) async fn verified(
        _config: ContainerRuntimeConfig,
        _verification: Arc<dyn ContainerBackendVerification>,
    ) -> Result<Self, String> {
        Err("unsupported: 容器 launcher 没有当前平台的受支持实现；不回退宿主".into())
    }

    pub fn descriptor(&self) -> &ExecutionBackendDescriptor {
        &self.descriptor
    }
    pub fn runtime_binding(&self) -> &ContainerRuntimeBinding {
        &self.binding
    }
}

#[cfg(not(target_os = "linux"))]
#[async_trait::async_trait]
impl BackendLauncher for ContainerBackendLauncher {
    fn backend_id(&self) -> &str {
        "container"
    }
    async fn start(&self, _job: &PreparedJob, _job_id: &str) -> Result<BackendJobHandle, String> {
        Err("unsupported: 容器 launcher 仅支持 Linux".into())
    }
    async fn poll(&self, _handle: &BackendJobHandle) -> BackendJobPoll {
        BackendJobPoll::Disconnected {
            detail: "unsupported: 容器 launcher 仅支持 Linux".into(),
        }
    }
    async fn cancel(&self, _handle: &BackendJobHandle) -> Result<(), String> {
        Err("unsupported: 无当前平台容器 owner".into())
    }
    async fn reap(&self, _handle: &BackendJobHandle) -> Result<JobOutcome, String> {
        Err("unsupported: 无当前平台容器 owner，不冒充已回收".into())
    }
}
