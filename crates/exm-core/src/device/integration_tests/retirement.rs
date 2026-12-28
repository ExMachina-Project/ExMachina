//! 以同一个原会话核对配置变更前后两代工具入口及内存适配器的实际状态。
use super::*;

#[tokio::test]
async fn disabling_or_deleting_devices_retires_the_original_session_tools_and_confirmation() {
    for delete in [false, true] {
        let f = Fixture::new(true);
        f.pair(false).await;
        f.pair(true).await;
        f.confirm();
        let service = f.core.devices();
        let original = service.records();
        let speaker = original.iter().find(|item| item.id == "speaker").unwrap();
        let camera = original.iter().find(|item| item.id == "camera").unwrap();
        assert_eq!(service.capture_confirmations.lock().len(), 1);
        let actor = "device-agent";
        let session = &f.session.id;
        let allowed = [ToolName::DeviceAudioPlay, ToolName::DeviceCameraCapture];
        let old = f.core.orchestrator();
        let offered = old.tools.device_tool_specs(actor, session, &allowed);
        assert_eq!(offered.len(), 2);
        for (tool, id) in [
            ("device.audio.play", "speaker"),
            ("device.camera.capture", "camera"),
        ] {
            let spec = offered.iter().find(|spec| spec.name == tool).unwrap();
            assert_eq!(
                spec.parameters["properties"]["deviceId"]["enum"],
                json!([id])
            );
        }
        assert!(old
            .tools
            .device_tool_specs("another-agent", session, &allowed)
            .is_empty());
        assert!(old.tools.device_tool_specs(actor, session, &[]).is_empty());

        let mut next = (*f.core.config()).clone();
        if delete {
            next.nexus.devices.clear();
        } else {
            next.experiments.device_connectivity.enabled = false;
        }
        f.core.apply_config_async(next).await.unwrap();
        let current = f.core.orchestrator();
        assert!(!Arc::ptr_eq(&old, &current));
        assert!(Arc::ptr_eq(&service, &f.core.devices()));
        assert_eq!(service.enabled(), delete);
        assert!(service.capture_confirmations.lock().is_empty());
        assert!(service.candidates().is_empty());
        assert!(!service.has_pending_connection_reclaims());
        assert!(!service.is_closed());
        if delete {
            assert!(service.records().is_empty());
            assert!(service.runtimes.read().is_empty());
        } else {
            assert_eq!(service.records(), original);
            assert!(service
                .snapshots()
                .iter()
                .all(|s| s.runtime.status == DeviceStatus::Disconnected));
        }
        for (backend, record) in [(&f.audio, speaker), (&f.camera, camera)] {
            let status = DeviceAdapter::status(backend.as_ref(), record)
                .await
                .unwrap();
            assert_eq!(status, DeviceStatus::Disconnected);
        }
        let asset = f.asset();
        for host in [&old, &current] {
            assert!(host
                .tools
                .device_tool_specs(actor, session, &allowed)
                .is_empty());
            for (tool, input) in [
                (
                    ToolName::DeviceAudioPlay,
                    json!({"deviceId":"speaker","asset":asset}),
                ),
                (ToolName::DeviceCameraCapture, json!({"deviceId":"camera"})),
            ] {
                let result = host
                    .tools
                    .execute(actor, session, &allowed, tool, &input)
                    .await;
                assert!(!result.ok && result.images.is_empty());
            }
        }
        assert!(service.active_requests().is_empty());
        assert!(f.core.store.pending_devices().unwrap().is_empty());
        assert!(f.audio.action_calls().is_empty());
        assert!(f.camera.action_calls().is_empty());
        assert!(crate::image_stash::take(session).is_empty());
        let audits = f.core.store.device_audits().unwrap();
        for device in ["camera", "speaker"] {
            let reclaimed = audits.iter().filter(|row| {
                row.action == "connection.reclaimed" && row.device_id.as_deref() == Some(device)
            });
            assert_eq!(reclaimed.count(), 1);
        }
        f.no_bodies_or_model_calls();
    }
}
