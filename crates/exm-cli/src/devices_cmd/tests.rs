//! 在单一隔离宿主内执行真实 Clap 分派和 TUI 面板命令。只有适配器和媒体是合成的。
use crate::panel::{Flow, Panel, PanelState};
use crate::{Cli, Commands};
use clap::Parser;
use exm_core::config::{ExmConfig, LlmProfile, ModelEntry};
use exm_core::device::{
    DeviceCandidate, DeviceCapability, DeviceKind, DeviceTransport, SimulatedAdapter,
};
use exm_core::types::{AgentDefinition, ToolName};
use exm_core::Core;
use serde_json::{json, Value};
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf, sync::Arc};

const AGENT: &str = "device-agent";
const AUDIO: &str = ".exmachina/outbox/voice.wav";
const WAV: &[u8] =
    b"RIFF&\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0@\x1f\0\0\x80>\0\0\x02\0\x10\0data\x02\0\0\0\0\0";
// 1 × 1 RGB PNG，直接比较媒体链回读值。
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0,
    0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 16, 140, 61, 9, 0, 1, 186,
    1, 56, 134, 164, 31, 39, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
// 固定 IP 字面量避免 DNS。发现至多返回首个内存候选，配对后另验适配器绑定。
const CAMERA_SCOPE: &str = "http://192.168.1.20/snapshot.jpg";

struct Home(PathBuf);
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    core: Arc<Core>,
    panel: Panel,
    state: PanelState,
    speaker: Arc<SimulatedAdapter>,
    camera: Arc<SimulatedAdapter>,
    home: Home,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let path =
            PathBuf::from("/tmp/opencode").join(format!("device-panel-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let home = Home(path);
        let workspace = home.0.join("project");
        fs::create_dir_all(workspace.join(".exmachina/outbox"))?;
        let mut cfg = ExmConfig::load_readonly(&home.0);
        cfg.data_dir = home.0.join("data");
        cfg.agents_dir = home.0.join("registry");
        cfg.workspace_root = workspace.canonicalize()?;
        cfg.memory_md_path = workspace.join("MEMORY.md");
        cfg.memory_enabled = false;
        cfg.use_mock = true;
        cfg.llm = Default::default();
        cfg.security = Default::default();
        cfg.hooks = Default::default();
        cfg.tools.custom.clear();
        cfg.mcp_servers.clear();
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        cfg.experiments = Default::default();
        cfg.experiments.device_connectivity.enabled = true;
        cfg.active_profile = "fixture".into();
        cfg.llm_profiles = vec![LlmProfile {
            id: "fixture".into(),
            name: "离线声明".into(),
            model: "vision".into(),
            models: vec![ModelEntry {
                model: "vision".into(),
                vision: true,
                ..Default::default()
            }],
            ..Default::default()
        }];
        let core = Arc::new(Core::with_config(cfg)?);
        let registry = core.registry();
        registry.create_group(Some("device-group".into()), "内存设备", "")?;
        let mut def: AgentDefinition = serde_json::from_value(json!({
            "identifier":AGENT, "name":"设备夹具", "tier":"orchestrator", "domain":"fixture", "description":"仅模拟设备",
            "modelRouting":{"purposes":{"vision":{"mode":"fixed","model":"fixture/vision"}}}
        }))?;
        def.tools = vec![ToolName::DeviceAudioPlay, ToolName::DeviceCameraCapture];
        registry.upsert_agent("device-group", def, None)?;
        registry.set_primary("device-group", AGENT)?;
        registry.set_active_single(None)?;
        registry.set_active_group("device-group")?;
        let session = core.store.create_session_in(
            "原会话",
            "device-group",
            Some(workspace.canonicalize()?.display().to_string()),
        )?;
        fs::write(workspace.join(AUDIO), WAV)?;
        core.store
            .outbox_push(&session.id, "voice", AUDIO, "内存音频")?;
        let speaker = Arc::new(SimulatedAdapter::new(
            "fixture-bt",
            DeviceTransport::Bluetooth,
        ));
        speaker.add_candidate(DeviceCandidate {
            id: "speaker".into(),
            name: "模拟音响".into(),
            transport: DeviceTransport::Bluetooth,
            kind: DeviceKind::Speaker,
            endpoint: None,
            capabilities: [DeviceCapability::AudioOutput].into(),
        });
        speaker.set_online("speaker", true);
        core.devices().register_adapter(speaker.clone())?;
        let camera = Arc::new(SimulatedAdapter::new(
            "fixture-frame",
            DeviceTransport::WifiHttpJpeg,
        ));
        camera.add_candidate(DeviceCandidate {
            id: "camera".into(),
            name: "模拟摄像头".into(),
            transport: DeviceTransport::WifiHttpJpeg,
            kind: DeviceKind::Camera,
            endpoint: Some(CAMERA_SCOPE.into()),
            capabilities: [DeviceCapability::ImageCapture].into(),
        });
        camera.set_image("camera", "image/png", PNG.to_vec());
        camera.set_online("camera", true);
        core.devices().register_adapter(camera.clone())?;
        let panel = Panel::new(workspace, home.0.join(".exmachina"), true);
        let state = PanelState {
            session_id: session.id,
            session_title: session.title,
            turns: 0,
        };
        Ok(Self {
            core,
            panel,
            state,
            speaker,
            camera,
            home,
        })
    }

    async fn command(&mut self, tui: bool, verb: &str, input: Value) -> anyhow::Result<()> {
        let mut args = vec![verb.to_owned()];
        if !input.is_null() {
            args.push(input.to_string());
        }
        if tui {
            let line = format!("/devices {}", args.join(" "));
            let flow = self
                .panel
                .dispatch(&self.core, &mut self.state, &line)
                .await?;
            assert_eq!(flow, Flow::Continue);
            return Ok(());
        }
        let cli = Cli::try_parse_from(
            ["exm", "devices", &self.state.session_id]
                .into_iter()
                .chain(args.iter().map(String::as_str)),
        )?;
        let Some(Commands::Devices { session_id, action }) = cli.command else {
            panic!("未进入设备命令")
        };
        super::run(&self.core, &session_id, action).await
    }

    async fn pair(&mut self, tui: bool, id: &str, capability: &str) -> anyhow::Result<()> {
        let (transport, scope, adapter) = match id {
            "speaker" => ("bluetooth", "fixture-bt", "fixture-bt"),
            "camera" => ("wifi_http_jpeg", CAMERA_SCOPE, "fixture-frame"),
            _ => unreachable!(),
        };
        self.command(
            tui,
            "manage",
            json!({"op":"discover","confirmed":true,
            "request":{"transport":transport,"scope":scope,"durationSecs":2,"maxResults":1}}),
        )
        .await?;
        let service = self.core.devices();
        assert_eq!(service.candidates()[0].id, id);
        let mut pair = json!({"op":"pair","device_id":id,"agent_id":AGENT,
            "session_id":self.state.session_id,"capabilities":[],"confirmed":false});
        assert!(self.command(tui, "manage", pair.clone()).await.is_err());
        assert!(!service.records().iter().any(|record| record.id == id));
        pair["confirmed"] = json!(true);
        self.command(tui, "manage", pair.clone()).await?;
        let record = service
            .records()
            .into_iter()
            .find(|record| record.id == id)
            .unwrap();
        assert!(record.grants.is_empty());
        assert_eq!(record.adapter_id.as_deref(), Some(adapter));
        pair["op"] = json!("grant");
        pair["capabilities"] = json!([capability]);
        self.command(tui, "manage", pair).await
    }
}

async fn walkthrough(tui: bool) -> anyhow::Result<()> {
    let mut f = Fixture::new()?;
    let session = f.state.session_id.clone();
    let foreign = f.core.store.create_session_in(
        "其他会话",
        "device-group",
        Some(f.core.config().workspace_root.display().to_string()),
    )?;
    f.command(tui, "list", Value::Null).await?;
    assert!(f.core.devices().candidates().is_empty());
    f.pair(tui, "speaker", "audio_output").await?;
    f.command(tui, "manage", json!({"op":"connect","device_id":"speaker"}))
        .await?;
    let play = json!({"deviceId":"speaker","agentId":AGENT,"asset":AUDIO});
    f.command(tui, "play", play.clone()).await?;
    assert_eq!(f.speaker.played(), [("speaker".to_string(), WAV.len())]);
    f.pair(tui, "camera", "image_capture").await?;
    let frame = json!({"deviceId":"camera","agentId":AGENT});
    assert!(f.command(tui, "capture", frame.clone()).await.is_err());
    f.command(
        tui,
        "manage",
        json!({"op":"confirm_camera","device_id":"camera","agent_id":AGENT,
        "session_id":session,"confirmed":true}),
    )
    .await?;
    assert!(f.camera.action_calls().is_empty());
    f.command(tui, "capture", frame.clone()).await?;
    assert!(f.command(tui, "capture", frame).await.is_err());
    assert_eq!(f.camera.action_calls().len(), 1);
    let encoded = exm_core::computer::b64_encode(PNG);
    assert_eq!(
        exm_core::image_stash::take(&session),
        [format!("data:image/png;base64,{encoded}")]
    );
    assert!(exm_core::image_stash::take(&foreign.id).is_empty());
    assert!(f.core.store.outbox_snapshot(&foreign.id)?.is_empty());
    f.speaker.set_online("speaker", false);
    let offline = f.command(tui, "play", play.clone()).await.unwrap_err();
    assert!(offline.to_string().contains("unavailable"));
    assert_eq!(f.speaker.played().len(), 1);
    let calls = f.speaker.action_calls();
    for id in ["speaker", "camera"] {
        f.command(tui, "manage", json!({"op":"revoke","device_id":id}))
            .await?;
    }
    assert!(f.command(tui, "play", play).await.is_err());
    assert_eq!(f.speaker.action_calls(), calls);
    f.command(
        tui,
        "manage",
        json!({"op":"disconnect","device_id":"speaker"}),
    )
    .await?;
    assert!(f.core.devices().active_requests().is_empty());
    let audit = fs::read_to_string(f.home.0.join("data/device_audit/events.jsonl"))?;
    let events = serde_json::to_string(&f.core.store.list_events(&session)?)?;
    for text in [&audit, &events] {
        assert!(text.contains("capture_finished") && text.contains("camera.visual_staging"));
        assert!(!text.contains(&encoded) && !text.contains(&exm_core::computer::b64_encode(WAV)));
    }
    assert_eq!(f.state.session_id, session);
    assert!(f.core.store.list_messages(&session, 0)?.is_empty());
    assert_eq!(f.core.store.usage_total(&session), (0, 0, 0));
    Ok(())
}

#[tokio::test]
async fn cli_device_commands_with_one_simulated_host() -> anyhow::Result<()> {
    walkthrough(false).await
}

#[tokio::test]
async fn tui_device_commands_with_one_simulated_host() -> anyhow::Result<()> {
    walkthrough(true).await
}
