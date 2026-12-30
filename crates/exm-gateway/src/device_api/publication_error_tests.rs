//! 只编写、不运行；仅核验真实HTTP错误编码，不把typed错误夹具冒充硬件验收。
use super::*;
use axum::body::to_bytes;

#[tokio::test]
async fn typed_publication_unknown_is_503_with_the_exact_request_and_no_replay_or_automatic_retry()
{
    let mut failure = DeviceError::new(
        DeviceErrorCategory::CommitUnconfirmed,
        "视觉暂存审计结果未知",
    );
    failure.request_id = Some("exact-publication-request".into());
    let response = response(Err(failure));
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024).await.unwrap()).unwrap();
    assert_eq!(value["requestId"], "exact-publication-request");
    assert_eq!(value["code"], "device_commit_unconfirmed");
    assert_eq!(value["commitUnconfirmed"], true);
    assert_eq!(value["replayAllowed"], false);
    assert_eq!(value["retryAutomatically"], false);
    assert_eq!(value["status"], "failed");
    assert!(value.get("stagedForSession").is_none());
}

#[tokio::test]
async fn non_unknown_typed_errors_keep_their_http_categories_instead_of_becoming_cancellation() {
    for (category, status) in [
        (DeviceErrorCategory::InvalidMedia, StatusCode::BAD_REQUEST),
        (DeviceErrorCategory::Forbidden, StatusCode::FORBIDDEN),
        (
            DeviceErrorCategory::Unavailable,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (DeviceErrorCategory::Cancelled, StatusCode::CONFLICT),
    ] {
        let mut failure = DeviceError::new(category, "发布被拒绝；不是成功");
        failure.request_id = Some("original-request".into());
        let response = response(Err(failure));
        assert_eq!(response.status(), status);
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(value["code"], category.as_str());
        assert_eq!(value["requestId"], "original-request");
        assert_eq!(value["commitUnconfirmed"], false);
        assert_eq!(value["replayAllowed"], false);
        assert_eq!(value["retryAutomatically"], false);
    }
}
