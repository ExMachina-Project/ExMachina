//! 固定本机 HTTP 替身，只处理合成媒体，不连接外部平台或读取凭据。
use super::*;
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};

#[derive(serde::Serialize, serde::Deserialize)]
struct Upload {
    record: MediaDeliveryRecord,
    bytes: Vec<u8>,
}

struct Remote {
    mode: usize,
    writes: AtomicUsize,
    reads: AtomicUsize,
    upload: parking_lot::Mutex<Option<Upload>>,
}

async fn publish(State(remote): State<Arc<Remote>>, Json(upload): Json<Upload>) -> Response {
    assert_eq!(digest(&upload.bytes), upload.record.artifact.sha256);
    let mut receipt = Connector::receipt(&upload.record);
    remote.writes.fetch_add(1, Ordering::SeqCst);
    *remote.upload.lock() = Some(upload);
    match remote.mode {
        1 => tokio::time::sleep(Duration::from_secs(2)).await,
        2 => {
            let stream = futures_util::stream::once(async {
                Err::<Vec<u8>, _>(std::io::Error::other("isolated response disconnected"))
            });
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from_stream(stream))
                .unwrap();
        }
        3 => receipt.request_fingerprint = "0".repeat(64),
        4 => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        _ => {}
    }
    Json(receipt).into_response()
}

async fn observe(State(remote): State<Arc<Remote>>, Path(delivery): Path<String>) -> Response {
    remote.reads.fetch_add(1, Ordering::SeqCst);
    let upload = remote.upload.lock();
    match upload
        .as_ref()
        .filter(|upload| upload.record.id == delivery)
    {
        Some(upload) => Json(Connector::receipt(&upload.record)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

struct HttpConnector {
    descriptor: MediaConnectorDescriptor,
    endpoint: String,
    client: reqwest::Client,
}

#[async_trait::async_trait]
impl MediaConnector for HttpConnector {
    fn descriptor(&self) -> MediaConnectorDescriptor {
        self.descriptor.clone()
    }

    async fn dispatch(
        &self,
        record: &MediaDeliveryRecord,
        bytes: &[u8],
    ) -> Result<MediaConnectorReceipt, MediaError> {
        let response = self
            .client
            .post(format!("{}/deliveries", self.endpoint))
            .json(&Upload {
                record: record.clone(),
                bytes: bytes.to_vec(),
            })
            .send()
            .await
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?
            .error_for_status()
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        response
            .json()
            .await
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))
    }

    async fn observe(
        &self,
        record: &MediaDeliveryRecord,
    ) -> Result<MediaConnectorObservation, MediaError> {
        let response = self
            .client
            .get(format!("{}/deliveries/{}", self.endpoint, record.id))
            .send()
            .await
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?
            .error_for_status()
            .map_err(|_| MediaError::unknown(Some(&record.request_id)))?;
        Ok(MediaConnectorObservation::Confirmed(
            response
                .json()
                .await
                .map_err(|_| MediaError::unknown(Some(&record.request_id)))?,
        ))
    }

    async fn request_cancel(&self, _: &MediaDeliveryRecord) -> Result<(), MediaError> {
        // 本替身没有取消协议，宿主不得把 future 结束视为远端动作已停止。
        Err(MediaError::new(
            "unsupported",
            "loopback fixture has no cancel protocol",
        ))
    }
}

struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
async fn real_http_receipts_bind_bytes_and_unknown_results_never_repeat_the_post() {
    for mode in 0..=4 {
        let rig = Rig::new(false);
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = format!("http://{address}");
        let remote = Arc::new(Remote {
            mode,
            writes: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            upload: Default::default(),
        });
        let app = Router::new()
            .route("/deliveries", post(publish))
            .route("/deliveries/:delivery", get(observe))
            .layer(DefaultBodyLimit::max(32 * 1024))
            .with_state(remote.clone());
        let _server = Server(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap()
        }));
        let mut descriptor = rig.connector.descriptor();
        descriptor.binding_fingerprint = digest(endpoint.as_bytes());
        descriptor.display_name = "Isolated loopback HTTP fixture".into();
        let connector = Arc::new(HttpConnector {
            descriptor,
            endpoint,
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(Duration::from_secs(1))
                .build()
                .unwrap(),
        });
        rig.service
            .register_connector(connector, rig.owner.clone())
            .unwrap();
        let pending = rig.propose();
        assert!(rig
            .service
            .dispatch(&rig.session, &pending.id, pending.revision)
            .await
            .is_err());
        assert_eq!(remote.writes.load(Ordering::SeqCst), 0);
        let approved = rig.approve(&pending);
        let result = rig
            .service
            .dispatch(&rig.session, &approved.id, approved.revision)
            .await;
        if mode == 0 {
            assert_eq!(result.unwrap().state, MediaDeliveryState::Published);
        } else {
            let error = result.unwrap_err();
            assert!(
                error.commit_unconfirmed && !error.replay_allowed && !error.retry_automatically
            );
            assert_eq!(
                rig.service.list(&rig.session.id).unwrap()[0].state,
                MediaDeliveryState::NeedsVerification
            );
            assert!(rig
                .service
                .dispatch(&rig.session, &approved.id, approved.revision)
                .await
                .is_err());
            let verified = rig
                .service
                .verify(&rig.session, &approved.id)
                .await
                .unwrap();
            assert_eq!(verified.state, MediaDeliveryState::Published);
            assert_eq!(rig.service.status(&rig.session.id)["admissionClosed"], true);
            assert_eq!(remote.reads.load(Ordering::SeqCst), 1);
        }
        let record = rig.service.list(&rig.session.id).unwrap().remove(0);
        assert_eq!(record.attempts, 1);
        assert_eq!(record.receipt.as_ref().unwrap().delivery_id, approved.id);
        assert_eq!(
            record.receipt.as_ref().unwrap().request_id,
            approved.request_id
        );
        assert_eq!(
            record.receipt.as_ref().unwrap().request_fingerprint,
            approved.fingerprint
        );
        assert_eq!(
            record.receipt.as_ref().unwrap().artifact_sha256,
            rig.artifact.sha256
        );
        assert_eq!(record.receipt.as_ref().unwrap().remote_id, "fixture-post");
        assert!(record.decision.is_some());
        let repeated = rig
            .service
            .verify(&rig.session, &record.id)
            .await
            .unwrap_err();
        assert_eq!(repeated.code, "conflict");
        assert_eq!(record.account_ref, approved.account_ref);
        assert_eq!(record.target_ref, approved.target_ref);
        assert_eq!(
            record.decision.as_ref().unwrap().fingerprint,
            approved.fingerprint
        );
        assert_eq!(remote.writes.load(Ordering::SeqCst), 1);
        assert_eq!(remote.reads.load(Ordering::SeqCst), usize::from(mode != 0));
        assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
        let upload = remote.upload.lock();
        let upload = upload.as_ref().unwrap();
        assert_eq!(upload.record.id, approved.id);
        assert_eq!(upload.record.fingerprint, approved.fingerprint);
        assert_eq!(upload.bytes, b"isolated artifact");
    }
}
