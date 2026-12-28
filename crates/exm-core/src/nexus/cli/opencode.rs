//! OpenCode 1.x 加载配置时可能补写 schema 和 .gitignore。每次执行只给它可丢弃的副本。
use anyhow::{anyhow, Context, Result};
use std::{env, fs, io, path::Path};
use tokio::process::Command;

pub(super) struct Home(tempfile::TempDir);

impl Home {
    pub(super) fn new() -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("exm-opencode-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        builder
            .tempdir()
            .map(Self)
            .map_err(|_| anyhow!("无法创建 OpenCode 临时目录"))
    }

    /// 版本检查和显式提供商均不需要本机账户。默认认证保留原数据目录中的登录态。
    pub(super) fn configure(&self, command: &mut Command, local_auth: bool) {
        let root = self.0.path();
        command
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env_remove("OPENCODE_CONFIG")
            .env_remove("OPENCODE_CONFIG_DIR")
            .env_remove("OPENCODE_CONFIG_CONTENT")
            .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
            .env("OPENCODE_DISABLE_EXTERNAL_SKILLS", "1")
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .env("OPENCODE_DISABLE_CLAUDE_CODE", "1");
        if !local_auth {
            command
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_STATE_HOME", root.join("state"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
                .env("OPENCODE_DISABLE_DEFAULT_PLUGINS", "1");
        }
    }

    pub(super) async fn with_local_settings(self) -> Result<Self> {
        let base = env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| env::home_dir().map(|home| home.join(".config")))
            .filter(|path| path.is_absolute())
            .context("无法定位 OpenCode 本机配置目录")?;
        // 阻塞复制期间由该任务持有临时目录，调用方取消也不会使写入与清理竞争。
        tokio::task::spawn_blocking(move || {
            self.copy_settings(&base)?;
            Ok(self)
        })
        .await
        .ok()
        .and_then(io::Result::ok)
        .context("无法隔离 OpenCode 本机配置")
    }

    fn copy_settings(&self, base: &Path) -> io::Result<()> {
        let source = base.join("opencode");
        let dest = self.0.path().join("config/opencode");
        fs::create_dir_all(&dest)?;
        for name in ["config.json", "opencode.json", "opencode.jsonc"] {
            let path = source.join(name);
            match fs::metadata(&path) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
                Ok(meta) if !meta.is_file() => return Err(io::ErrorKind::InvalidData.into()),
                Ok(_) => {}
            }
            let mut from = fs::File::open(path)?;
            let mut to = fs::File::create_new(dest.join(name))?;
            io::copy(&mut from, &mut to)?;
        }
        Ok(())
    }
}

#[test]
fn local_settings_are_independent_and_limited_to_config_files() {
    let original = tempfile::tempdir().unwrap();
    let source = original.path().join("opencode");
    fs::create_dir(&source).unwrap();
    for file in [
        "opencode.jsonc",
        "config.json",
        "opencode.json",
        "auth.json",
        "plugin.js",
    ] {
        fs::write(source.join(file), file).unwrap();
    }
    let home = Home::new().unwrap();
    home.copy_settings(original.path()).unwrap();
    let copied = home.0.path().join("config/opencode");
    assert_eq!(fs::read_dir(&copied).unwrap().count(), 3);
    for name in ["config.json", "opencode.json", "opencode.jsonc"] {
        assert_eq!(fs::read_to_string(copied.join(name)).unwrap(), name);
        fs::write(copied.join(name), "changed").unwrap();
        assert_eq!(fs::read_to_string(source.join(name)).unwrap(), name);
    }
    drop(home);
    assert!(!copied.exists());
}
