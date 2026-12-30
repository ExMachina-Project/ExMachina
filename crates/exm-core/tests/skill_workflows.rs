//! 技能示例真实执行：隔离项目、受管 terminal、产物回读和依赖拒绝。
//! 这是本地技能验收，不代替可选工作台容器或真实模型验收。
#![cfg(target_os = "linux")]

#[allow(dead_code)]
#[path = "support/agent_acceptance.rs"]
mod acceptance_fixture;

use acceptance_fixture::IsolatedProject;
use exm_core::config::SecurityConfig;
use exm_core::registry::LocalRegistry;
use exm_core::store::Store;
use exm_core::tools::{ToolGateway, ToolResult};
use exm_core::types::ToolName;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SKILLS: [&str; 5] = [
    "source-research",
    "data-transform",
    "document-delivery",
    "media-delivery",
    "speech-delivery",
];
const ALLOW: &[ToolName] = &[
    ToolName::SkillRead,
    ToolName::Read,
    ToolName::Terminal,
    ToolName::Filesystem,
    ToolName::WebFetch,
    ToolName::WebSearch,
    ToolName::Speech,
];

fn skill_text(id: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../entities/skills")
        .join(id)
        .join("SKILL.md");
    std::fs::read_to_string(path).unwrap()
}

fn sample(id: &str) -> String {
    let text = skill_text(id);
    let (_, body) = text
        .split_once("```python\n")
        .expect("skill Python example");
    body.split_once("\n```").unwrap().0.to_string()
}

fn gateway(fixture: &IsolatedProject) -> (ToolGateway, Arc<Store>, String) {
    let entities = fixture.root().join("entities");
    for id in SKILLS {
        let dir = entities.join("skills").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), skill_text(id)).unwrap();
    }
    let registry = Arc::new(LocalRegistry::new(entities).unwrap());
    let store = Arc::new(Store::open(fixture.root().join("data")).unwrap());
    let session = store
        .create_session_in(
            "skill fixture",
            "fixture",
            Some(fixture.project().to_string_lossy().into_owned()),
        )
        .unwrap();
    let (events, _) = tokio::sync::broadcast::channel(64);
    let gateway = ToolGateway::new(
        fixture.project(),
        store.clone(),
        registry,
        events,
        SecurityConfig {
            exec_approval: "off".into(),
            terminal_timeout_secs: 45,
            ..Default::default()
        },
    );
    (gateway, store, session.id)
}

async fn run_sample(
    gateway: &ToolGateway,
    session: &str,
    project: &Path,
    id: &str,
    without_site_packages: bool,
) -> ToolResult {
    let filename = format!("{id}-sample.py");
    std::fs::write(project.join(&filename), sample(id)).unwrap();
    gateway
        .execute(
            "skill-worker",
            session,
            ALLOW,
            ToolName::Terminal,
            &json!({
                "command": format!("python3 -I -B {}{filename}", if without_site_packages { "-S " } else { "" }),
                "timeoutSecs": 40,
            }),
        )
        .await
}

fn sha256(path: &Path) -> String {
    format!("{:x}", Sha256::digest(std::fs::read(path).unwrap()))
}

async fn deliver(gateway: &ToolGateway, store: &Store, session: &str, path: &str) {
    let result = gateway
        .execute(
            "skill-worker",
            session,
            ALLOW,
            ToolName::Filesystem,
            &json!({"op": "send_file", "path": path}),
        )
        .await;
    assert!(result.ok, "file delivery failed: {:?}", result.error);
    let files = store.outbox_drain(session).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], path);
}

fn input_dir(project: &Path) -> PathBuf {
    let input = project.join("input");
    std::fs::create_dir_all(&input).unwrap();
    input
}

#[test]
fn content_skills_are_parseable_bounded_and_have_specific_dependency_contracts() {
    let fixture = IsolatedProject::new("content-skills-catalog");
    let (gateway, _, _) = gateway(&fixture);
    drop(gateway);
    let registry = LocalRegistry::new(fixture.root().join("entities")).unwrap();
    let (skills, diagnostics) = registry.load_skills_readonly_diagnostics().unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(skills.len(), SKILLS.len());
    for skill in skills {
        assert!(!skill.required_tools.is_empty());
        assert!(!skill.dependencies.is_empty());
        assert_eq!(skill.source, "builtin");
        assert!(skill.instructions.chars().count() + skill.id.len() + 40 <= 8_192);
        for heading in [
            "## 依赖",
            "## 步骤",
            "## 退出条件",
            "## 失败处理",
            "## 可重复验收",
        ] {
            assert!(
                skill.instructions.contains(heading),
                "{} missing {heading}",
                skill.id
            );
        }
        assert!(skill.instructions.contains("个人") || skill.instructions.contains("隐私"));
        assert!(skill.instructions.contains("BLOCKED") || skill.instructions.contains("受阻"));
    }
}

#[tokio::test]
async fn data_example_roundtrips_three_formats_and_delivers_real_files_without_overwriting() {
    let fixture = IsolatedProject::new("data-skill");
    let (gateway, store, session) = gateway(&fixture);
    let input = input_dir(fixture.project()).join("amounts.csv");
    std::fs::write(&input, "category,amount\nA,1.25\nB,2.00\nA,0.75\n").unwrap();
    let original = sha256(&input);
    let result = run_sample(
        &gateway,
        &session,
        fixture.project(),
        "data-transform",
        false,
    )
    .await;
    assert!(result.ok, "{:?}", result.error);
    let json_path = fixture.project().join("artifacts/data.json");
    let summary: Value = serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
    assert_eq!(
        summary,
        json!({"rows":3, "totalCents":400, "groups":[{"category":"A","cents":200},{"category":"B","cents":200}]})
    );
    let connection = rusqlite::Connection::open_with_flags(
        fixture.project().join("artifacts/data.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*), SUM(cents) FROM amounts", [], |row| Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?
            )))
            .unwrap(),
        (3, 400)
    );
    assert_eq!(
        std::fs::read_to_string(fixture.project().join("artifacts/data.csv"))
            .unwrap()
            .replace("\r\n", "\n"),
        "category,cents\nA,200\nB,200\n"
    );
    assert_eq!(sha256(&input), original);
    for path in [
        "artifacts/data.json",
        "artifacts/data.csv",
        "artifacts/data.sqlite",
    ] {
        let digest = sha256(&fixture.project().join(path));
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(fixture.project().join("artifacts/data.manifest.json")).unwrap(),
        )
        .unwrap();
        assert!(
            manifest
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["path"] == path && entry["sha256"] == digest),
            "persisted manifest must contain the actual digest (tool text can redact long hex)"
        );
        deliver(&gateway, &store, &session, path).await;
    }
    let digest = sha256(&json_path);
    let again = run_sample(
        &gateway,
        &session,
        fixture.project(),
        "data-transform",
        false,
    )
    .await;
    assert!(!again.ok);
    assert!(again.error.unwrap_or_default().contains("不覆盖"));
    assert_eq!(sha256(&json_path), digest);
}

#[tokio::test]
async fn invalid_data_is_blocked_before_producing_an_artifact() {
    for row in ["A,no-number", "A,0.001", ",2.00", "A,1.00,extra"] {
        let fixture = IsolatedProject::new("data-skill-invalid");
        let (gateway, _, session) = gateway(&fixture);
        std::fs::write(
            input_dir(fixture.project()).join("amounts.csv"),
            format!("category,amount\n{row}\n"),
        )
        .unwrap();
        let result = run_sample(
            &gateway,
            &session,
            fixture.project(),
            "data-transform",
            false,
        )
        .await;
        assert!(!result.ok);
        assert!(result.error.unwrap_or_default().contains("BLOCKED"));
        assert!(!fixture.project().join("artifacts").exists());
    }
}

#[tokio::test]
async fn document_markdown_roundtrips_and_missing_binary_parsers_block_without_outputs() {
    for kind in ["markdown", "pdf", "docx", "xlsx"] {
        let fixture = IsolatedProject::new("document-skill");
        let (gateway, store, session) = gateway(&fixture);
        let input = input_dir(fixture.project()).join("document.json");
        std::fs::write(
            &input,
            json!({"format":kind,"text":"DOCUMENT-ORACLE-6F2A"}).to_string(),
        )
        .unwrap();
        let result = run_sample(
            &gateway,
            &session,
            fixture.project(),
            "document-delivery",
            true,
        )
        .await;
        if kind == "markdown" {
            assert!(result.ok, "{:?}", result.error);
            let text =
                std::fs::read_to_string(fixture.project().join("artifacts/document.md")).unwrap();
            assert!(text.contains("DOCUMENT-ORACLE-6F2A"));
            deliver(&gateway, &store, &session, "artifacts/document.md").await;
        } else {
            assert!(!result.ok, "-S fixture has no optional parser for {kind}");
            assert!(result
                .error
                .unwrap_or_default()
                .contains("缺少解析器或生成器"));
            assert!(!fixture.project().join("artifacts").exists());
        }
    }
}

#[tokio::test]
#[ignore = "需要显式安装可选文档适配依赖；不是容器验收"]
async fn optional_document_adapters_generate_and_reread_actual_binary_formats() {
    for kind in ["pdf", "docx", "xlsx"] {
        let fixture = IsolatedProject::new("document-adapters-skill");
        let (gateway, store, session) = gateway(&fixture);
        let input = input_dir(fixture.project()).join("document.json");
        std::fs::write(
            &input,
            json!({"format":kind,"text":"DOCUMENT-ORACLE-6F2A"}).to_string(),
        )
        .unwrap();
        let original = sha256(&input);
        let result = run_sample(
            &gateway,
            &session,
            fixture.project(),
            "document-delivery",
            false,
        )
        .await;
        assert!(result.ok, "{kind}: {:?}", result.error);
        let path = format!("artifacts/document.{kind}");
        let bytes = std::fs::read(fixture.project().join(&path)).unwrap();
        assert!(if kind == "pdf" {
            bytes.starts_with(b"%PDF-")
        } else {
            bytes.starts_with(b"PK\x03\x04")
        });
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(fixture.project().join("artifacts/document.manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["sha256"], sha256(&fixture.project().join(&path)));
        assert!(result.output.contains("\"reread\": true"));
        assert_eq!(sha256(&input), original);
        deliver(&gateway, &store, &session, &path).await;
    }
}

#[tokio::test]
async fn media_example_converts_a_real_wave_and_rereads_exact_output_frames() {
    let fixture = IsolatedProject::new("media-skill");
    let (gateway, store, session) = gateway(&fixture);
    let input = input_dir(fixture.project()).join("audio.wav");
    // 1 秒、8kHz、单声道 16bit PCM。生成器是夹具，不是模型自述。
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32 + 16000).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&8000u32.to_le_bytes());
    wav.extend_from_slice(&16000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&16000u32.to_le_bytes());
    wav.resize(16044, 0);
    std::fs::write(&input, wav).unwrap();
    let original = sha256(&input);
    let result = run_sample(
        &gateway,
        &session,
        fixture.project(),
        "media-delivery",
        false,
    )
    .await;
    assert!(result.ok, "{:?}", result.error);
    let path = fixture.project().join("artifacts/clip.wav");
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WAVE");
    let data = bytes.windows(4).position(|bytes| bytes == b"data").unwrap();
    assert_eq!(
        u32::from_le_bytes(bytes[data + 4..data + 8].try_into().unwrap()),
        4000
    );
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(fixture.project().join("artifacts/media.manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["sha256"], sha256(&path));
    assert_eq!(sha256(&input), original);
    deliver(&gateway, &store, &session, "artifacts/clip.wav").await;
    let again = run_sample(
        &gateway,
        &session,
        fixture.project(),
        "media-delivery",
        false,
    )
    .await;
    assert!(!again.ok && again.error.unwrap_or_default().contains("不覆盖"));
}

#[tokio::test]
async fn research_example_uses_loopback_fetch_receipt_and_rejects_an_invented_quote() {
    let app = axum::Router::new().route(
        "/source",
        axum::routing::get(|| async {
            axum::response::Html("<title>Research fixture</title><p>SOURCE-ORACLE-194B</p>")
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/source", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let fixture = IsolatedProject::new("research-skill");
    let (gateway, store, session) = gateway(&fixture);
    let response = gateway
        .execute_with_call_id(
            "skill-worker",
            &session,
            ALLOW,
            ToolName::WebFetch,
            &json!({"url":url,"maxChars":2000}),
            Some("source-fetch-call"),
        )
        .await;
    assert!(response.ok, "{:?}", response.error);
    assert!(response.output.contains("SOURCE-ORACLE-194B"));
    let input = input_dir(fixture.project());
    std::fs::write(input.join("source.txt"), response.output).unwrap();
    let metadata = |quote: &str| {
        json!({"url":url,"quote":quote,"receipt":format!("session:{session}/tool:source-fetch-call")}).to_string()
    };
    std::fs::write(input.join("source.json"), metadata("SOURCE-ORACLE-194B")).unwrap();
    let result = run_sample(
        &gateway,
        &session,
        fixture.project(),
        "source-research",
        false,
    )
    .await;
    assert!(result.ok, "{:?}", result.error);
    let path = fixture.project().join("artifacts/research.md");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("SOURCE-ORACLE-194B")
            && text.contains("source-fetch-call")
            && text.contains(&url)
    );
    deliver(&gateway, &store, &session, "artifacts/research.md").await;
    let original = sha256(&path);
    std::fs::write(
        input.join("source.json"),
        metadata("INVENTED-QUOTE-NOT-IN-SOURCE"),
    )
    .unwrap();
    let rejected = run_sample(
        &gateway,
        &session,
        fixture.project(),
        "source-research",
        false,
    )
    .await;
    assert!(
        !rejected.ok
            && rejected
                .error
                .unwrap_or_default()
                .contains("摘录不在本次正文中")
    );
    assert_eq!(sha256(&path), original);
    server.abort();
}

#[tokio::test]
async fn content_skill_discovery_keeps_missing_backend_and_model_distinct_from_permissions() {
    let fixture = IsolatedProject::new("content-skill-gates");
    let (gateway, _, session) = gateway(&fixture);
    let get = |allow: Vec<ToolName>| {
        let gateway = &gateway;
        let session = &session;
        async move {
            let result = gateway
                .execute(
                    "skill-worker",
                    session,
                    &allow,
                    ToolName::SkillRead,
                    &json!({"op":"list"}),
                )
                .await;
            assert!(result.ok, "{:?}", result.error);
            serde_json::from_str::<Value>(&result.output).unwrap()
        }
    };
    let catalog = get(ALLOW.to_vec()).await;
    let lookup = |id: &str| {
        catalog["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|skill| skill["id"] == id)
            .unwrap()
    };
    assert_eq!(
        lookup("source-research")["dependencyStatus"],
        "missing_dependency"
    );
    assert_eq!(
        lookup("speech-delivery")["dependencyStatus"],
        "missing_dependency"
    );
    assert!(lookup("speech-delivery")["requirements"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["name"] == "model.speech" && check["status"] == "missing_dependency"));
    assert_eq!(
        lookup("document-delivery")["dependencyStatus"],
        "declared_unverified"
    );
    let restricted = get(vec![ToolName::SkillRead, ToolName::Read]).await;
    assert!(restricted["skills"]
        .as_array()
        .unwrap()
        .iter()
        .all(|skill| skill["dependencyStatus"] == "permission_denied"));
    assert!(
        !fixture.project().join("artifacts").exists(),
        "discovery must not execute samples"
    );
}

#[tokio::test]
async fn speech_skill_checks_slot_without_generating_then_delivers_real_audio_in_its_session() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fixture = IsolatedProject::new("speech-skill");
    let (gateway, store, session) = gateway(&fixture);
    let absent = gateway
        .execute(
            "skill-worker",
            &session,
            ALLOW,
            ToolName::SkillRead,
            &json!({"op":"read", "id":"speech-delivery"}),
        )
        .await;
    assert!(absent.ok);
    let absent: Value = serde_json::from_str(&absent.output).unwrap();
    assert_eq!(absent["dependencyStatus"], "missing_dependency");
    assert!(!fixture.project().join(".exmachina/outbox").exists());

    // 确定性替身只生成静音 MP3 来验证格式与接线，不冒充真实 TTS/发音验收。
    let generated = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        fixture
            .spawn_process(
                "ffmpeg",
                &[
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=8000:cl=mono",
                    "-t",
                    "0.1",
                    "-c:a",
                    "libmp3lame",
                    "-f",
                    "mp3",
                    "pipe:1",
                ],
            )
            .await
            .unwrap()
            .wait_output()
            .await
            .unwrap()
    })
    .await
    .unwrap();
    assert!(generated.status.success());
    assert!(!generated.stdout.is_empty());
    let audio = generated.stdout;
    let expected = audio.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    gateway.set_speech_synth(Arc::new(move |text| {
        assert_eq!(text, "synthetic fixture");
        observed.fetch_add(1, Ordering::SeqCst);
        let audio = audio.clone();
        Box::pin(async move { Ok(audio) })
    }));
    let ready = gateway
        .execute(
            "skill-worker",
            &session,
            ALLOW,
            ToolName::SkillRead,
            &json!({"op":"read", "id":"speech-delivery"}),
        )
        .await;
    let ready: Value = serde_json::from_str(&ready.output).unwrap();
    assert_eq!(ready["dependencyStatus"], "ready");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "discovery must not call TTS"
    );

    let result = gateway
        .execute(
            "skill-worker",
            &session,
            ALLOW,
            ToolName::Speech,
            &json!({"text":"synthetic fixture"}),
        )
        .await;
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(store.outbox_drain("other-session").unwrap().is_empty());
    let files = store.outbox_drain(&session).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["kind"], "voice");
    let path = fixture.project().join(files[0]["path"].as_str().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), expected);
    let probe = fixture
        .spawn_process(
            "ffprobe",
            &[
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name",
                "-of",
                "json",
                path.to_str().unwrap(),
            ],
        )
        .await
        .unwrap()
        .wait_output()
        .await
        .unwrap();
    assert!(probe.status.success());
    let info: Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(info["streams"][0]["codec_name"], "mp3");
}
