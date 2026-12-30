//! Filesystem-backed JSON/JSONL store used by the current Core `Store` implementation.
//! `SqliteStore` remains a separate implementation; Core does not select it.
//!
//! 设计：
//!   - 单条文档：`{root}/{collection}/{id}.json`，原子写（临时文件 + rename）
//!   - 追加日志：`{root}/{collection}/{key}.jsonl`（事件、消息、审计），读时解析
//!   - 分桶索引：`{root}/{collection}/{bucket}.json`（倒排词项等大映射），按哈希分桶，
//!     写入只重写受影响的分桶 → 避免整表重写

use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub(crate) mod windows;

pub const TERM_BUCKETS: usize = 64;

/// 最后同步复核明确拒绝且尚未执行 rename；只证明目标文档未由本次写入发布，
/// 不证明调用方此前的历史追加或其他文件操作没有副作用。
#[derive(Debug, thiserror::Error)]
#[error("durable_write_rejected：{reason}；未替换目标文档")]
pub(crate) struct DurableWriteRejected {
    reason: String,
}

pub struct FsDb {
    root: PathBuf,
    /// 保护分桶文件的读改写（单进程内串行化即可）
    lock: Mutex<()>,
}

impl FsDb {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(&root)?;
        Ok(FsDb {
            root,
            lock: Mutex::new(()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn coll_dir(&self, collection: &str) -> Result<PathBuf> {
        let dir = self.root.join(collection);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn doc_path(&self, collection: &str, id: &str) -> Result<PathBuf> {
        Ok(self
            .coll_dir(collection)?
            .join(format!("{}.json", sanitize(id))))
    }

    // ---------------- 文档读写 ----------------

    pub fn put<T: Serialize>(&self, collection: &str, id: &str, value: &T) -> Result<()> {
        let path = self.doc_path(collection, id)?;
        let data = serde_json::to_vec_pretty(value)?;
        atomic_write(&path, &data).with_context(|| format!("写入失败: {}", path.display()))
    }

    pub fn get<T: DeserializeOwned>(&self, collection: &str, id: &str) -> Result<Option<T>> {
        let path = self.doc_path(collection, id)?;
        match std::fs::read(&path) {
            Ok(bytes) => {
                Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
                    format!("解析失败: {}", path.display())
                })?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 操作发送边界的耐久单文档提交；不改变既有 put 的兼容语义。
    /// rename 后同步失败属于结果不确定，调用者必须关闭准入并重开核验。
    /// 当前仅提供 POSIX 的原子替换/文件及目录同步；其他平台明确拒绝，不能降级 put。
    pub(crate) fn put_durable<T: Serialize>(
        &self,
        collection: &str,
        id: &str,
        value: &T,
    ) -> Result<()> {
        self.put_durable_checked(collection, id, value, &|| Ok(()))
    }

    /// 临时文件完整写入并同步后、原子替换之前做同步复核；回调不得重入同域协调锁。
    /// 复核拒绝保留原错误类型并标注目标未发布；rename/目录同步错误仍属提交未知。
    pub(crate) fn put_durable_checked<T: Serialize>(
        &self,
        collection: &str,
        id: &str,
        value: &T,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        #[cfg(not(unix))]
        {
            let _ = (collection, id, value, check);
            anyhow::bail!("当前平台没有经过接线的耐久操作账本后端");
        }
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let path = self.doc_path(collection, id)?;
            let tmp = path.with_extension(format!("{}.tmp", crate::types::new_id()));
            let data = serde_json::to_vec(value)?;
            let result = (|| -> Result<()> {
                let mut file = std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&tmp)?;
                file.write_all(&data)?;
                file.sync_all()?;
                drop(file);
                check().map_err(|error| {
                    let rejected = DurableWriteRejected {
                        reason: error.to_string(),
                    };
                    error.context(rejected)
                })?;
                std::fs::rename(&tmp, &path)?;
                self.sync_collection_ancestors(path.parent().context("缺少账本目录")?)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            result.map_err(|error| {
                if error.downcast_ref::<DurableWriteRejected>().is_some() {
                    error
                } else {
                    error.context("耐久账本提交失败")
                }
            })
        }
    }

    pub fn delete(&self, collection: &str, id: &str) -> Result<()> {
        let path = self.doc_path(collection, id)?;
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    /// 和耐久替换共用目录同步边界；删除/同步错误由调用方按结果未知处理，不自动重试。
    pub(crate) fn delete_durable(&self, collection: &str, id: &str) -> Result<()> {
        anyhow::ensure!(cfg!(unix), "当前平台缺少耐久文档删除后端");
        let path = self.doc_path(collection, id)?;
        remove_if_exists(&path)?;
        self.sync_collection_ancestors(path.parent().context("缺少文档目录")?)
    }

    /// memory/history 等嵌套集合的中间目录也须同步，不能只同步末层与数据根。
    fn sync_collection_ancestors(&self, directory: &Path) -> Result<()> {
        anyhow::ensure!(directory.starts_with(&self.root), "集合目录不在数据根内");
        let mut current = directory;
        loop {
            std::fs::File::open(current)?.sync_all()?;
            if current == self.root {
                return Ok(());
            }
            current = current.parent().context("集合目录缺少数据根")?;
        }
    }

    pub fn exists(&self, collection: &str, id: &str) -> Result<bool> {
        Ok(self.doc_path(collection, id)?.exists())
    }

    /// 列出集合内全部文档（按 id 排序，保证确定性）
    pub fn list<T: DeserializeOwned>(&self, collection: &str) -> Result<Vec<T>> {
        let dir = self.coll_dir(collection)?;
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|x| x == "json").unwrap_or(false))
            .collect();
        files.sort();
        let mut out = Vec::with_capacity(files.len());
        for f in files {
            let bytes = std::fs::read(&f)?;
            match serde_json::from_slice::<T>(&bytes) {
                Ok(v) => out.push(v),
                Err(e) => eprintln!("[fsdb] 跳过损坏文档 {}: {e}", f.display()),
            }
        }
        Ok(out)
    }

    /// 权限/迁移前置枚举不能沿用管理列表的“跳过损坏记录”语义。
    /// 在返回任何文档前完整解码；目录错误、链接、超限或损坏均阻止调用者继续。
    pub(crate) fn list_strict<T: DeserializeOwned>(
        &self,
        collection: &str,
        max_bytes: usize,
    ) -> Result<Vec<(String, T)>> {
        self.list_strict_bounded(collection, max_bytes, usize::MAX, usize::MAX)
    }

    /// 保护/预算快照有集合级上限；满额或读取不完整必须由调用方保守阻止治理。
    pub(crate) fn list_strict_bounded<T: DeserializeOwned>(
        &self,
        collection: &str,
        max_bytes: usize,
        max_documents: usize,
        max_total_bytes: usize,
    ) -> Result<Vec<(String, T)>> {
        self.list_strict_matching(
            collection,
            max_bytes,
            max_documents,
            max_total_bytes,
            |_| true,
        )
    }

    /// 按原文档键隔离不同会话的容量与解码错误；命中范围内仍逐条严格读取。
    pub(crate) fn list_strict_matching<T: DeserializeOwned>(
        &self,
        collection: &str,
        max_bytes: usize,
        max_documents: usize,
        max_total_bytes: usize,
        matches: impl Fn(&str) -> bool,
    ) -> Result<Vec<(String, T)>> {
        use std::io::Read;
        let dir = self.root.join(collection);
        match std::fs::symlink_metadata(&dir) {
            Ok(metadata) => anyhow::ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "严格集合目录不可为链接或非常规目录"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let path = entry.path();
                if !matches(
                    path.file_stem()
                        .and_then(|name| name.to_str())
                        .context("严格集合文档键无效")?,
                ) {
                    continue;
                }
                anyhow::ensure!(
                    entry.file_type()?.is_file(),
                    "严格集合含非常规文档：{}",
                    entry.path().display()
                );
                anyhow::ensure!(
                    paths.len() < max_documents,
                    "严格集合文档数量超过保护快照上限"
                );
                paths.push(entry.path());
            }
        }
        paths.sort();
        let mut total = 0usize;
        paths
            .into_iter()
            .map(|path| {
                let mut options = std::fs::OpenOptions::new();
                options.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                }
                let file = options.open(&path)?;
                anyhow::ensure!(file.metadata()?.is_file(), "严格集合文档不是常规文件");
                let mut bytes = Vec::new();
                file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
                anyhow::ensure!(
                    bytes.len() <= max_bytes,
                    "严格集合文档超过大小上限：{}",
                    path.display()
                );
                total = total
                    .checked_add(bytes.len())
                    .ok_or_else(|| anyhow::anyhow!("严格集合总大小溢出"))?;
                anyhow::ensure!(total <= max_total_bytes, "严格集合总大小超过保护快照上限");
                let key = path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .context("严格集合文档键无效")?
                    .to_owned();
                Ok((
                    key,
                    serde_json::from_slice(&bytes)
                        .with_context(|| format!("严格集合文档损坏：{}", path.display()))?,
                ))
            })
            .collect()
    }

    /// 敏感耐久状态的有界只读读取，不建目录、不跟随文档/集合链接。
    pub(crate) fn get_bounded<T: DeserializeOwned>(
        &self,
        collection: &str,
        id: &str,
        max_bytes: usize,
    ) -> Result<Option<T>> {
        use std::io::Read;
        anyhow::ensure!(
            !id.is_empty() && sanitize(id) == id && sanitize(collection) == collection,
            "严格文档引用无效"
        );
        let dir = self.root.join(collection);
        match std::fs::symlink_metadata(&dir) {
            Ok(metadata) => anyhow::ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "严格文档集合不是常规目录"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let path = dir.join(format!("{id}.json"));
        anyhow::ensure!(
            !std::fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.file_type().is_symlink()),
            "严格文档不可为链接"
        );
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(file.metadata()?.is_file(), "严格文档不是常规文件");
        let mut bytes = Vec::new();
        file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() <= max_bytes, "严格文档超限");
        Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
            format!("严格文档损坏：{}", path.display())
        })?))
    }

    pub fn count(&self, collection: &str) -> Result<usize> {
        let dir = self.coll_dir(collection)?;
        Ok(std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
            .count())
    }

    // ---------------- 追加日志（JSONL） ----------------

    pub fn append_line<T: Serialize>(&self, collection: &str, key: &str, value: &T) -> Result<()> {
        use std::io::Write;
        let path = self
            .coll_dir(collection)?
            .join(format!("{}.jsonl", sanitize(key)));
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        f.write_all(&line)?;
        Ok(())
    }

    pub fn delete_lines(&self, collection: &str, key: &str) -> Result<()> {
        let path = self
            .coll_dir(collection)?
            .join(format!("{}.jsonl", sanitize(key)));
        remove_if_exists(&path.with_extension("jsonl.tmp"))?;
        Ok(remove_if_exists(&path)?)
    }

    /// 读取追加日志；`tail` 为 0 表示全部
    pub fn read_lines<T: DeserializeOwned>(
        &self,
        collection: &str,
        key: &str,
        tail: usize,
    ) -> Result<Vec<T>> {
        let path = self
            .coll_dir(collection)?
            .join(format!("{}.jsonl", sanitize(key)));
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        let mut items = parse_lines(&content);
        if tail > 0 && items.len() > tail {
            items = items.split_off(items.len() - tail);
        }
        Ok(items)
    }

    /// 在解码前按实际字节限制日志读取，不能信任调用方保存的大小。
    pub(crate) fn read_lines_bounded<T: DeserializeOwned>(
        &self,
        collection: &str,
        key: &str,
        limit: usize,
    ) -> Result<Vec<T>> {
        self.read_lines_bounded_mode(collection, key, limit, false)
    }

    /// 预算台账不能把末尾半行、坏行或读取失败当成零用量。
    pub(crate) fn read_lines_complete_bounded<T: DeserializeOwned>(
        &self,
        collection: &str,
        key: &str,
        limit: usize,
    ) -> Result<Vec<T>> {
        self.read_lines_bounded_mode(collection, key, limit, true)
    }

    fn read_lines_bounded_mode<T: DeserializeOwned>(
        &self,
        collection: &str,
        key: &str,
        limit: usize,
        require_complete: bool,
    ) -> Result<Vec<T>> {
        use std::io::Read;

        if require_complete {
            anyhow::ensure!(
                !key.is_empty()
                    && sanitize(key) == key
                    && collection.split('/').all(|part| !part.is_empty()
                        && !matches!(part, "." | "..")
                        && sanitize(part) == part),
                "严格日志引用无效"
            );
            // 集合允许 memory/history 这类既有层级，但每层都必须是根内常规目录，
            // 不能因只检查末层而跟随父目录链接或接受路径穿越。
            let mut dir = self.root.clone();
            for part in collection.split('/') {
                dir.push(part);
                match std::fs::symlink_metadata(&dir) {
                    Ok(metadata) => anyhow::ensure!(
                        metadata.is_dir() && !metadata.file_type().is_symlink(),
                        "严格日志集合不可为链接或非常规目录"
                    ),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(Vec::new())
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }

        let path = self
            .root
            .join(collection)
            .join(format!("{}.jsonl", sanitize(key)));
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        let file = match open_bounded_log(options, &path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() <= limit, "日志超过读取上限（{limit} 字节）");
        // 只容忍末尾未写完的一行；中间损坏不可伪装成连续的输出。
        let complete = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        anyhow::ensure!(
            !require_complete || complete == bytes.len(),
            "严格日志含未完成尾行，不能当作完整空记录继续"
        );
        std::str::from_utf8(&bytes[..complete])?
            .lines()
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    }

    pub(crate) fn append_line_durable<T: Serialize>(
        &self,
        collection: &str,
        key: &str,
        value: &T,
    ) -> Result<()> {
        let dir = self.coll_dir(collection)?;
        let path = dir.join(format!("{}.jsonl", sanitize(key)));
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        #[cfg(windows)]
        {
            windows::append_durable(&path, &line)
        }
        #[cfg(not(windows))]
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            let mut file = open_bounded_log(options, &path)?;
            file.write_all(&line)?;
            file.sync_all()?;
            self.sync_collection_ancestors(&dir)
        }
    }

    /// 唯一写者已核验完整旧日志后，以精确原偏移追加一个有界批次；不截断、不修复、不重试。
    pub(crate) fn append_lines_durable_bounded<T: Serialize>(
        &self,
        collection: &str,
        key: &str,
        items: &[T],
        expected_bytes: u64,
        limit: usize,
    ) -> Result<()> {
        use std::io::Write;
        anyhow::ensure!(cfg!(unix), "当前平台缺少耐久版本日志追加后端");
        let mut bytes = Vec::new();
        for item in items {
            serde_json::to_writer(&mut bytes, item)?;
            bytes.push(b'\n');
        }
        anyhow::ensure!(
            expected_bytes
                .checked_add(bytes.len() as u64)
                .is_some_and(|size| size <= limit as u64),
            "版本日志追加超过完整读取上限"
        );
        let dir = self.coll_dir(collection)?;
        let path = dir.join(format!("{}.jsonl", sanitize(key)));
        let mut options = std::fs::OpenOptions::new();
        options.create(expected_bytes == 0).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = open_bounded_log(options, &path)?;
        anyhow::ensure!(
            file.metadata()?.len() == expected_bytes,
            "版本日志已变化；拒绝在未知偏移续写"
        );
        file.write_all(&bytes)?;
        file.sync_all()?;
        self.sync_collection_ancestors(&dir)
    }

    /// 重写追加日志（用于容量裁剪）
    pub fn rewrite_lines<T: Serialize>(
        &self,
        collection: &str,
        key: &str,
        items: &[T],
    ) -> Result<()> {
        let path = self
            .coll_dir(collection)?
            .join(format!("{}.jsonl", sanitize(key)));
        let mut buf = Vec::new();
        for it in items {
            serde_json::to_writer(&mut buf, it)?;
            buf.push(b'\n');
        }
        atomic_write(&path, &buf)
    }

    /// Inbound provenance must not acknowledge a non-durable message rewrite.
    /// This is deliberately scoped; ordinary historical rewrite semantics do
    /// not change, and a failed sync never triggers an automatic retry.
    pub(crate) fn rewrite_lines_durable<T: Serialize>(
        &self,
        collection: &str,
        key: &str,
        items: &[T],
    ) -> Result<()> {
        self.rewrite_lines_durable_checked(collection, key, items, &|| Ok(()))
    }

    /// 原文同步完成后、发布前最后核权；拒绝保留原错误类型，不替换已存日志。
    pub(crate) fn rewrite_lines_durable_checked<T: Serialize>(
        &self,
        collection: &str,
        key: &str,
        items: &[T],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        #[cfg(not(unix))]
        {
            let _ = (collection, key, items, check);
            anyhow::bail!("当前平台缺少已验证的耐久来源日志替换后端");
        }
        #[cfg(unix)]
        {
            use std::{io::Write, os::unix::fs::OpenOptionsExt};
            let path = self
                .coll_dir(collection)?
                .join(format!("{}.jsonl", sanitize(key)));
            let tmp = path.with_extension(format!("{}.tmp", crate::types::new_id()));
            let mut bytes = Vec::new();
            for item in items {
                serde_json::to_writer(&mut bytes, item)?;
                bytes.push(b'\n');
                anyhow::ensure!(
                    bytes.len() <= 16 * 1024 * 1024,
                    "耐久来源消息超过完整读取上限"
                );
            }
            let result = (|| -> Result<()> {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&tmp)?;
                file.write_all(&bytes)?;
                file.sync_all()?;
                check().map_err(|error| {
                    let rejected = DurableWriteRejected {
                        reason: error.to_string(),
                    };
                    error.context(rejected)
                })?;
                std::fs::rename(&tmp, &path)?;
                std::fs::File::open(path.parent().context("缺少来源日志目录")?)?.sync_all()?;
                std::fs::File::open(&self.root)?.sync_all()?;
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            result
        }
    }

    /// 单写者日志：有空间就追加，否则把有界尾部写入固定暂存文件后替换。
    pub(crate) fn write_lines_bounded<'a, T: Serialize + 'a>(
        &self,
        collection: &str,
        key: &str,
        items: impl IntoIterator<Item = &'a T>,
        append_at: Option<usize>,
        limit: usize,
    ) -> Result<()> {
        use std::io::Write;

        let path = self
            .coll_dir(collection)?
            .join(format!("{}.jsonl", sanitize(key)));
        let capacity = limit.saturating_sub(append_at.unwrap_or(0));
        let mut buf = Vec::new();
        for item in items {
            serde_json::to_writer(&mut buf, item)?;
            buf.push(b'\n');
            anyhow::ensure!(buf.len() <= capacity, "后台日志写入超过字节上限");
        }
        if let Some(offset) = append_at {
            let mut options = std::fs::OpenOptions::new();
            options.create(offset == 0).append(true);
            let mut file = open_bounded_log(options, &path)?;
            anyhow::ensure!(
                file.metadata()?.len() == offset as u64,
                "后台日志未处于预期追加位置"
            );
            return Ok(file.write_all(&buf)?);
        }
        let scratch = path.with_extension("jsonl.tmp");
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&scratch)?;
        let result = file.write_all(&buf);
        drop(file);
        let result = result.and_then(|()| replace_file(&scratch, &path));
        if result.is_err() {
            let _ = remove_if_exists(&scratch);
        }
        result.map_err(Into::into)
    }

    /// 枚举集合内全部追加日志的行（跨 key 合并；坏行跳过不致命）。
    /// 与 `list`（.json 文档集合）相对——追加日志集合（tool_audit 等）的
    /// 全量读取用这里。
    pub fn list_all_lines<T: DeserializeOwned>(&self, collection: &str) -> Result<Vec<T>> {
        let dir = self.coll_dir(collection)?;
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false))
            .collect();
        files.sort();
        let mut out = Vec::new();
        for f in files {
            let content = match std::fs::read_to_string(&f) {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            for line in content.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<T>(line) {
                    Ok(v) => out.push(v),
                    Err(e) => eprintln!("[fsdb] 跳过损坏日志行 {}: {e}", f.display()),
                }
            }
        }
        Ok(out)
    }

    // ---------------- 分桶大映射（倒排索引等） ----------------

    pub fn bucket_id(term: &str) -> usize {
        let mut h: u64 = 1469598103934665603;
        for b in term.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(1099511628211);
        }
        (h as usize) % TERM_BUCKETS
    }

    /// 读-改-写一个分桶映射（回调内完成修改）。
    /// `key` 同时用于定位分桶与作为映射键传给回调，避免借用冲突。
    pub fn with_bucket_map<V, F>(&self, collection: &str, key: &str, mut f: F) -> Result<()>
    where
        V: DeserializeOwned + Serialize + Clone,
        F: FnMut(&str, &mut std::collections::HashMap<String, V>),
    {
        let _guard = self.lock.lock();
        let dir = self.coll_dir(collection)?;
        let path = dir.join(format!("bucket-{:02}.json", Self::bucket_id(key)));
        let mut map: std::collections::HashMap<String, V> = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => std::collections::HashMap::new(),
        };
        f(key, &mut map);
        atomic_write(&path, &serde_json::to_vec(&map)?)
    }

    /// 读取包含指定键的分桶映射
    pub fn read_bucket_map<V: DeserializeOwned>(
        &self,
        collection: &str,
        term: &str,
    ) -> Result<std::collections::HashMap<String, V>> {
        let dir = self.coll_dir(collection)?;
        let path = dir.join(format!("bucket-{:02}.json", Self::bucket_id(term)));
        match std::fs::read(&path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
            Err(_) => Ok(std::collections::HashMap::new()),
        }
    }

    /// 清空分桶目录（索引重建用）
    pub fn clear_buckets(&self, collection: &str) -> Result<()> {
        let dir = self.coll_dir(collection)?;
        for e in std::fs::read_dir(&dir)?.filter_map(|e| e.ok()) {
            if e.path()
                .file_name()
                .map(|n| n.to_string_lossy().starts_with("bucket-"))
                .unwrap_or(false)
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
        Ok(())
    }

    /// 分桶映射中的键总数（倒排词项数统计）
    pub fn bucket_key_count(&self, collection: &str) -> Result<usize> {
        let dir = self.coll_dir(collection)?;
        let mut total = 0;
        for e in std::fs::read_dir(&dir)?.filter_map(|e| e.ok()) {
            let name = e
                .path()
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !name.starts_with("bucket-") {
                continue;
            }
            if let Ok(bytes) = std::fs::read(e.path()) {
                let map: std::collections::HashMap<String, serde_json::Value> =
                    serde_json::from_slice(&bytes).unwrap_or_default();
                total += map.len();
            }
        }
        Ok(total)
    }
}

fn parse_lines<T: DeserializeOwned>(content: &str) -> Vec<T> {
    // 容忍崩溃残留的半行；需要连续序号的读者另行验证日志范围。
    content
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// 原子写：同目录唯一临时文件 + rename。
/// tmp 带唯一后缀（`{name}.{new_id()}.tmp`）：并发写同目标不共用同一 tmp 文件，
/// 避免交错后 rename 出半截内容（审计竞态 P1-5 场景B）。
/// rename 语义按平台分流：Linux/POSIX rename 原子覆盖目标——不存在 remove→rename
/// 之间的"文件不存在"窗口（场景A：读者瞬时得 NotFound，flow 绑定被顺手删）；
/// Windows rename 到已存在目标需先删（std 保持 errno 行为），保留回退。
fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", crate::types::new_id()));
    let result = std::fs::write(&tmp, data).and_then(|()| replace_file(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(Into::into)
}

fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(not(unix))]
    remove_if_exists(to)?;
    std::fs::rename(from, to)
}

fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn open_bounded_log(options: std::fs::OpenOptions, path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    let options = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = options;
        // 不跟随末端符号链接，也不因意外的 FIFO 阻塞读写。
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        options
    };
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
        return Err(std::io::Error::other("后台日志不是普通文件"));
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("后台日志不是普通文件"));
    }
    Ok(file)
}

/// 文件名安全化：路径分隔符与保留字符替换
pub(crate) fn sanitize(id: &str) -> String {
    id.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\n' | '\r' => '_',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(windows, unix))]
    fn durable_append_preserves_concurrent_first_writers_and_fails_on_non_file() {
        let dir = std::env::temp_dir().join(format!("fsdb 并发-{}", uuid::Uuid::new_v4()));
        let db = FsDb::open(&dir).unwrap();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for id in 0..8 {
                let (dir, barrier) = (&dir, &barrier);
                scope.spawn(move || {
                    let writer = FsDb::open(dir).unwrap();
                    barrier.wait();
                    writer.append_line_durable("usage", "session", &id).unwrap();
                });
            }
        });
        let mut rows = db
            .read_lines_complete_bounded::<u32>("usage", "session", 1024)
            .unwrap();
        rows.sort_unstable();
        assert_eq!(rows, (0..8).collect::<Vec<_>>());
        assert_eq!(std::fs::read_dir(dir.join("usage")).unwrap().count(), 1);
        let blocked = dir.join("usage/blocked.jsonl");
        std::fs::create_dir(&blocked).unwrap();
        assert!(db.append_line_durable("usage", "blocked", &42).is_err());
        assert!(blocked.is_dir());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn 文档临时文件同步后复核拒绝不替换目标且保留原原因() {
        let dir = PathBuf::from("/tmp/opencode")
            .join(format!("fsdb-final-check-{}", uuid::Uuid::new_v4()));
        let db = FsDb::open(&dir).unwrap();
        db.put_durable(
            "memory/entries",
            "entry-a",
            &serde_json::json!({"version":1}),
        )
        .unwrap();
        let path = dir.join("memory/entries/entry-a.json");
        let before = std::fs::read(&path).unwrap();
        let checked = std::cell::Cell::new(false);
        let error = db
            .put_durable_checked(
                "memory/entries",
                "entry-a",
                &serde_json::json!({"version":2}),
                &|| {
                    let temporary = std::fs::read_dir(path.parent().unwrap())?
                        .collect::<std::io::Result<Vec<_>>>()?
                        .into_iter()
                        .find(|entry| {
                            entry
                                .path()
                                .extension()
                                .is_some_and(|extension| extension == "tmp")
                        })
                        .context("未命中临时文件同步后的替换窗口")?;
                    let staged: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(temporary.path())?)?;
                    anyhow::ensure!(
                        staged["version"] == 2 && std::fs::read(&path)? == before,
                        "复核必须在替换之前"
                    );
                    checked.set(true);
                    anyhow::bail!("原来源已撤销")
                },
            )
            .unwrap_err();
        assert!(checked.get());
        assert!(error.downcast_ref::<DurableWriteRejected>().is_some());
        assert!(error.to_string().contains("原来源已撤销"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "只清理本次临时文件"
        );
        db.put_durable(
            "memory/entries",
            "entry-a",
            &serde_json::json!({"version":2}),
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn 嵌套版本日志耐久有界追加要求精确旧偏移_拒绝不截断() {
        let dir =
            PathBuf::from("/tmp/opencode").join(format!("fsdb-version-{}", uuid::Uuid::new_v4()));
        let db = FsDb::open(&dir).unwrap();
        let first = serde_json::json!({"version":1});
        db.append_lines_durable_bounded(
            "memory/history",
            "entry-a",
            std::slice::from_ref(&first),
            0,
            1024,
        )
        .unwrap();
        let path = dir.join("memory/history/entry-a.jsonl");
        let before = std::fs::read(&path).unwrap();
        let next = serde_json::json!({"version":2});
        assert!(db
            .append_lines_durable_bounded(
                "memory/history",
                "entry-a",
                std::slice::from_ref(&next),
                0,
                1024
            )
            .is_err());
        assert!(db
            .append_lines_durable_bounded(
                "memory/history",
                "entry-a",
                std::slice::from_ref(&next),
                before.len() as u64,
                before.len()
            )
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        db.append_lines_durable_bounded(
            "memory/history",
            "entry-a",
            std::slice::from_ref(&next),
            before.len() as u64,
            1024,
        )
        .unwrap();
        assert_eq!(
            db.read_lines_complete_bounded::<serde_json::Value>("memory/history", "entry-a", 1024)
                .unwrap(),
            vec![first, next]
        );
        db.put_durable(
            "memory/entries",
            "entry-a",
            &serde_json::json!({"id":"entry-a"}),
        )
        .unwrap();
        db.delete_durable("memory/entries", "entry-a").unwrap();
        assert!(db
            .get::<serde_json::Value>("memory/entries", "entry-a")
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 文档读写与追加日志() {
        let dir = std::env::temp_dir().join(format!("fsdb-{}", uuid::Uuid::new_v4()));
        let db = FsDb::open(&dir).unwrap();
        db.put("sessions", "s1", &serde_json::json!({"id":"s1","n":1}))
            .unwrap();
        let got: Option<serde_json::Value> = db.get("sessions", "s1").unwrap();
        assert_eq!(got.unwrap()["n"], 1);
        assert_eq!(db.list::<serde_json::Value>("sessions").unwrap().len(), 1);

        for i in 0..5 {
            db.append_line("events", "s1", &serde_json::json!({"i": i}))
                .unwrap();
        }
        let tail: Vec<serde_json::Value> = db.read_lines("events", "s1", 2).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[1]["i"], 4);

        db.with_bucket_map::<Vec<String>, _>("terms", "记忆", |key, m| {
            m.entry(key.to_string()).or_default().push("e1".into());
        })
        .unwrap();
        let m: std::collections::HashMap<String, Vec<String>> =
            db.read_bucket_map("terms", "记忆").unwrap();
        assert_eq!(m["记忆"], vec!["e1".to_string()]);

        db.delete("sessions", "s1").unwrap();
        assert!(db
            .get::<serde_json::Value>("sessions", "s1")
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
