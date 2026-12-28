//! 离线命令必须在可执行文件的默认主线程栈上运行，测试线程栈无法覆盖这条路径。
use std::path::PathBuf;
use std::process::{Command, Output};

struct OfflineCli(PathBuf);

impl OfflineCli {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("exm-offline-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn run(&self, bin: &str, args: &[&str]) -> Output {
        let output = Command::new(bin)
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join(".config"))
            .env("XDG_DATA_HOME", self.0.join(".local/share"))
            .output()
            .unwrap();
        assert!(
            !self.0.join(".exmachina").exists(),
            "离线命令初始化了工作区"
        );
        output
    }
}

impl Drop for OfflineCli {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const EXM: &str = env!("CARGO_BIN_EXE_exm");

#[test]
fn cli_version_flag_exits_zero() {
    let cli = OfflineCli::new();
    for name in [EXM, env!("CARGO_BIN_EXE_exmachina")] {
        let out = cli.run(name, &["--version"]);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            out.status.success(),
            "{name} --version 应退出码 0，实得 {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        // 版本号来自 CARGO_PKG_VERSION（形如 "0.6.0"），不误拉起 TUI
        assert!(
            stdout.contains(env!("CARGO_PKG_VERSION")),
            "{name} --version 输出应含版本号，实得：{stdout}"
        );
    }
}

#[test]
fn cli_short_version_flag_matches_long() {
    let cli = OfflineCli::new();
    let long = cli.run(EXM, &["--version"]);
    let short = cli.run(EXM, &["-V"]);
    assert!(long.status.success() && short.status.success());
    assert_eq!(long.stdout, short.stdout, "--version 与 -V 输出应一致");
}

#[test]
fn offline_openapi_export_ignores_session_and_matches_stdout() {
    let cli = OfflineCli::new();
    let file = cli.run(EXM, &["openapi", "--out", "openapi.json"]);
    assert!(
        file.status.success(),
        "{}",
        String::from_utf8_lossy(&file.stderr)
    );
    let exported = std::fs::read(cli.0.join("openapi.json")).unwrap();
    let document: serde_json::Value = serde_json::from_slice(&exported).unwrap();
    assert_eq!(document["openapi"], "3.1.0");
    assert!(document["paths"]["/api/openapi.json"]["get"].is_object());

    let stdout = cli.run(EXM, &["--session", "missing", "openapi"]);
    assert!(
        stdout.status.success(),
        "{}",
        String::from_utf8_lossy(&stdout.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&stdout.stdout).unwrap(),
        document
    );
}

#[test]
fn offline_export_preserves_json_errors_and_print_precedence() {
    let cli = OfflineCli::new();
    let failure = cli.run(EXM, &["--output-format=json", "openapi", "--out", "."]);
    assert_eq!(failure.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&failure.stdout).unwrap();
    assert_eq!(error["ok"], false);
    assert_eq!(error["status"], "failed");

    let print = cli.run(
        EXM,
        &["--print", " ", "openapi", "--out", "unexpected.json"],
    );
    assert_eq!(print.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&print.stderr).contains("空输入"));
    assert!(!cli.0.join("unexpected.json").exists());
}
