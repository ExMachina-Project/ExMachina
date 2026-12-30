//! 仅编写未运行：后续授权保存失败不能把已执行的审批动作包装成404或可重放。
use super::*;
use axum::body::to_bytes;

#[tokio::test]
async fn approval_config_conflict_preserves_possible_execution_without_replaying_or_leaking_a_receipt(
) {
    let response = decision_error(
        "original-approval",
        anyhow::Error::new(exm_core::ConfigRevisionConflict)
            .context("原执行已完成，后续授权保存失败"),
    );
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(value["approvalId"], "original-approval");
    assert_eq!(value["code"], "config_revision_conflict");
    assert_eq!(value["commitUnconfirmed"], false);
    assert_eq!(value["actionMayHaveCompleted"], true);
    assert_eq!(value["retryAutomatically"], false);
    assert_eq!(value["replayAllowed"], false);
    assert!(value.get("receipt").is_none() && value.get("result").is_none());
}

#[tokio::test]
async fn device_commit_unknown_wins_over_a_wrapped_config_conflict_at_the_approval_http_boundary() {
    let mut device = exm_core::device::DeviceError::new(
        exm_core::device::DeviceErrorCategory::CommitUnconfirmed,
        "PRIVATE-DEVICE-DIAGNOSTICS",
    );
    device.request_id = Some("exact-device-request".into());
    let response = decision_error(
        "original-approval",
        anyhow::Error::new(device).context(exm_core::ConfigRevisionConflict),
    );
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["approvalId"], "original-approval");
    assert_eq!(value["requestId"], "exact-device-request");
    assert_eq!(value["code"], "device_commit_unconfirmed");
    assert_eq!(value["commitUnconfirmed"], true);
    assert_eq!(value["actionMayHaveCompleted"], true);
    assert_eq!(value["replayAllowed"], false);
    assert!(!String::from_utf8(bytes.to_vec())
        .unwrap()
        .contains("PRIVATE-DEVICE-DIAGNOSTICS"));
}
