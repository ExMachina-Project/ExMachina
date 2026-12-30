//! 单独由 rustc 编译成同名假 CLI。只在单元测试的临时目录运行。
use std::{env, fs, io::Read, time::Duration};

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["--version"] {
        assert!(env::var_os("EXM_NEXUS_CLI_API_KEY").is_none());
        assert!(env::var_os("OPENCODE_CONFIG_CONTENT").is_none());
        let config = std::path::PathBuf::from(env::var_os("XDG_CONFIG_HOME").unwrap());
        let home = config.parent().unwrap();
        assert!(home
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("exm-opencode-"));
        assert!(home.is_dir());
        fs::write("cli-home", home.to_str().unwrap()).unwrap();
        println!(
            "{}",
            fs::read_to_string("cli-version").unwrap_or_else(|_| "1.14.0".into())
        );
        return;
    }
    if args[0] == "run" {
        let home = std::path::PathBuf::from(fs::read_to_string("cli-home").unwrap());
        let config = std::path::PathBuf::from(env::var_os("XDG_CONFIG_HOME").unwrap());
        assert_eq!(config, home.join("config"));
        if env::var_os("EXM_NEXUS_CLI_API_KEY").is_some() {
            assert!(!config.join("opencode/opencode.json").exists());
            for key in ["XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
                assert!(std::path::Path::new(&env::var_os(key).unwrap()).starts_with(&home));
            }
        }
        fs::create_dir_all(config.join("opencode")).unwrap();
        fs::write(config.join("opencode/.gitignore"), "*").unwrap();
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    assert!(!input.is_empty());
    assert!(!args.iter().any(|a| a.contains(&input)));
    fs::write("cli-input", &input).unwrap();
    fs::write("cli-started", "ready").unwrap();
    if input.contains("SLEEP-SPAWN-TEST") {
        std::thread::sleep(Duration::from_secs(60));
        fs::write("cli-finished", "late").unwrap();
    }
    if input.contains("FIXTURE-FAIL") {
        eprintln!("fixture-secret-error");
        std::process::exit(7);
    }
    if input == "FIXTURE-OVERFLOW" {
        println!("{}", "x".repeat(4 * 1024 * 1024 + 1));
        return;
    }
    let result = match args[0].as_str() {
        "exec" => {
            assert_eq!(args.last().unwrap(), "-");
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"fixture-reply"}}
{"type":"turn.completed"}"#
        }
        "-p" => {
            r#"{"type":"result","subtype":"success","is_error":false,"result":"fixture-reply"}"#
        }
        "run" => {
            assert!(args.windows(2).any(|args| args == ["--title", "EXMACHINA"]));
            r#"{"type":"text","part":{"text":"fixture-reply"}}
{"type":"step_finish","part":{"reason":"stop"}}"#
        }
        _ => panic!("native command expected"),
    };
    println!("{result}");
}
