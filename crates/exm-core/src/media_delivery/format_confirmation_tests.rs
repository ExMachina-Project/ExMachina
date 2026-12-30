use super::*;

fn silent_wave() -> Vec<u8> {
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(1636u32.to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(8000u32.to_le_bytes());
    bytes.extend(16000u32.to_le_bytes());
    bytes.extend(2u16.to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(1600u32.to_le_bytes());
    bytes.extend([0; 1600]);
    bytes
}

// The validator promises box structure only. These bytes do not claim a playable video.
fn structured_mp4() -> Vec<u8> {
    let mut bytes = Vec::new();
    for (kind, body) in [
        (b"ftyp", b"isom0000".as_slice()),
        (b"moov", b"x".as_slice()),
        (b"mdat", b"x".as_slice()),
    ] {
        bytes.extend(((body.len() + 8) as u32).to_be_bytes());
        bytes.extend(kind);
        bytes.extend(body);
    }
    bytes
}

#[test]
fn supported_formats_reread_exact_bytes_and_keep_their_actual_validation_limits() {
    let rig = Rig::new(false);
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let samples = [
        (
            "image.png",
            png.into_inner(),
            "image",
            MediaKind::Image,
            "image/png",
            "inline_image",
            "bounded_image_decode_checked_not_content_reviewed",
            None,
        ),
        (
            "silence.wav",
            silent_wave(),
            "audio",
            MediaKind::Audio,
            "audio/wav",
            "download_not_played",
            "audio_frames_duration_checked_not_played",
            Some(100),
        ),
        (
            "structure.mp4",
            structured_mp4(),
            "video",
            MediaKind::Video,
            "video/mp4",
            "download_not_watched",
            "container_structure_checked_not_decoded_or_watched",
            None,
        ),
        (
            "document.pdf",
            b"%PDF-1.7 header-footer fixture %%EOF".to_vec(),
            "document",
            MediaKind::Document,
            "application/pdf",
            "download_renderer_unverified",
            "header_footer_checked_renderer_unavailable",
            None,
        ),
        (
            "data.json",
            br#"{"fixture":true}"#.to_vec(),
            "document",
            MediaKind::Document,
            "text/plain; charset=utf-8",
            "download_only",
            "utf8_structure_checked_not_content_reviewed",
            None,
        ),
    ];
    for (name, bytes, declared, kind, mime, preview, validation, duration) in samples {
        let relative = format!(".exmachina/outbox/{name}");
        std::fs::write(rig.root.join("workspace").join(&relative), &bytes).unwrap();
        let (artifact, observed) =
            inspect(&rig.session, Some("task-one".into()), &relative, declared).unwrap();
        assert_eq!(observed, bytes);
        assert_eq!(artifact.source_session, rig.session.id);
        assert_eq!(
            artifact.project_root,
            rig.session.workspace.as_deref().unwrap()
        );
        assert_eq!(artifact.task_id.as_deref(), Some("task-one"));
        assert_eq!(artifact.bytes, bytes.len() as u64);
        assert_eq!(artifact.sha256, digest(&bytes));
        assert_eq!(
            (artifact.kind.clone(), artifact.mime_type.as_str()),
            (kind, mime)
        );
        assert_eq!(artifact.preview_capability, preview);
        assert_eq!(artifact.validation, validation);
        assert_eq!(artifact.duration_ms, duration);
        assert_eq!(
            inspect_artifact_for_task(&rig.session, &artifact, "task-one").unwrap(),
            (artifact, bytes)
        );
    }
    assert!(rig.service.list(&rig.session.id).unwrap().is_empty());
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
}

#[test]
fn malformed_format_or_missing_decoder_never_becomes_a_media_proposal() {
    let rig = Rig::new(false);
    for (name, bytes, declared, code) in [
        (
            "broken.png",
            b"not an image".to_vec(),
            "image",
            "invalid_media",
        ),
        ("renamed.mp3", silent_wave(), "audio", "invalid_media"),
        ("broken.wav", b"RIFF".to_vec(), "audio", "invalid_media"),
        (
            "truncated.mp4",
            structured_mp4()[..20].to_vec(),
            "video",
            "invalid_media",
        ),
        (
            "broken.pdf",
            b"%PDF-1.7 missing footer".to_vec(),
            "document",
            "invalid_media",
        ),
        (
            "broken.json",
            b"{broken}".to_vec(),
            "document",
            "invalid_media",
        ),
        ("broken.txt", vec![0xff], "document", "invalid_media"),
        (
            "unsupported.webp",
            b"RIFF fixture".to_vec(),
            "image",
            "missing_dependency",
        ),
        ("empty.txt", Vec::new(), "document", "invalid_media"),
    ] {
        let relative = format!(".exmachina/outbox/{name}");
        std::fs::write(rig.root.join("workspace").join(&relative), bytes).unwrap();
        assert_eq!(
            inspect(&rig.session, Some("task-one".into()), &relative, declared)
                .unwrap_err()
                .code,
            code,
            "{name}"
        );
    }
    let large = ".exmachina/outbox/too-large.bin";
    std::fs::File::create(rig.root.join("workspace").join(large))
        .unwrap()
        .set_len(MAX_MEDIA_BYTES + 1)
        .unwrap();
    assert_eq!(
        inspect(&rig.session, None, large, "file").unwrap_err().code,
        "invalid_media"
    );
    assert!(rig.service.list(&rig.session.id).unwrap().is_empty());
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn task_waiver_does_not_confirm_another_proposal_or_the_following_task() {
    let rig = Rig::new(true);
    let first = rig.propose();
    let waived = rig
        .service
        .decide(
            &rig.session,
            &first.id,
            first.revision,
            &first.fingerprint,
            "local-fixture-owner",
            MediaDecision::WaiveForThisTask,
        )
        .unwrap();
    assert_eq!(
        rig.service
            .dispatch(&rig.session, &waived.id, waived.revision)
            .await
            .unwrap()
            .state,
        MediaDeliveryState::Published
    );
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
    let propose = |task: &str, request: &str| {
        let artifact = inspect(&rig.session, Some(task.into()), &rig.artifact.path, "file")
            .unwrap()
            .0;
        rig.service
            .propose(
                &rig.session,
                artifact,
                MediaDeliveryInput {
                    request_id: request.into(),
                    task_id: task.into(),
                    path: rig.artifact.path.clone(),
                    connector_id: "fixture".into(),
                    account_ref: "account".into(),
                    target_ref: "target".into(),
                    action: MediaAction::Publish,
                    caption: "isolated task boundary".into(),
                },
            )
            .unwrap()
    };
    let second = propose("task-one", "second-proposal");
    assert_eq!(second.state, MediaDeliveryState::AwaitingUserConfirmation);
    assert!(second.decision.is_none());
    assert!(rig
        .service
        .dispatch(&rig.session, &second.id, second.revision)
        .await
        .is_err());
    rig.service.begin_task(&rig.session.id, "task-two");
    let following = propose("task-two", "following-task");
    assert_eq!(
        following.state,
        MediaDeliveryState::AwaitingUserConfirmation
    );
    assert!(following.decision.is_none());
    assert!(rig
        .service
        .dispatch(&rig.session, &following.id, following.revision)
        .await
        .is_err());
    assert!(rig
        .service
        .decide(
            &rig.session,
            &second.id,
            second.revision,
            &second.fingerprint,
            "local-fixture-owner",
            MediaDecision::WaiveForThisTask
        )
        .is_err());
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
}
