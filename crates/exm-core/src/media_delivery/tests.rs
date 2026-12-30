//! 开发回归，留待统一测试阶段运行；只使用隔离文件和内存连接器。
use super::*;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

type PublicationHook = Box<dyn FnOnce(&MediaDeliveryRecord) + Send>;
struct Owner {
    authorized: Arc<AtomicBool>,
    settlements: Arc<AtomicUsize>,
    completion: Arc<AtomicBool>,
    delay_phase: Arc<AtomicUsize>,
    on_published: Arc<parking_lot::Mutex<Option<PublicationHook>>>,
    store: Arc<crate::store::Store>,
    settled: Arc<parking_lot::Mutex<std::collections::BTreeSet<String>>>,
}
struct Lease {
    authorized: Arc<AtomicBool>,
    settlements: Arc<AtomicUsize>,
    completion: Arc<AtomicBool>,
    delay_phase: Arc<AtomicUsize>,
    on_published: Arc<parking_lot::Mutex<Option<PublicationHook>>>,
    store: Arc<crate::store::Store>,
    settled: Arc<parking_lot::Mutex<std::collections::BTreeSet<String>>>,
}
impl MediaDispatchOwner for Owner {
    fn reserve(
        &self,
        _: &MediaDeliveryRecord,
        _: bool,
    ) -> Result<Box<dyn MediaResourceLease>, MediaError> {
        if self.delay_phase.load(Ordering::SeqCst) == 1 {
            std::thread::sleep(Duration::from_millis(1100));
        }
        Ok(Box::new(Lease {
            authorized: self.authorized.clone(),
            settlements: self.settlements.clone(),
            completion: self.completion.clone(),
            delay_phase: self.delay_phase.clone(),
            on_published: self.on_published.clone(),
            store: self.store.clone(),
            settled: self.settled.clone(),
        }))
    }
}
impl MediaResourceLease for Lease {
    fn check_dispatched(&self, record: &MediaDeliveryRecord) -> Result<(), MediaError> {
        let hook = if record.state == MediaDeliveryState::Published {
            self.on_published.lock().take()
        } else {
            None
        };
        if let Some(hook) = hook {
            hook(record);
        }
        if self.authorized.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(MediaError::new("forbidden", "夹具授权撤销"))
        }
    }
    fn confirm_completion(
        &self,
        _: &MediaDeliveryRecord,
        _: &MediaConnectorReceipt,
    ) -> Result<(), MediaError> {
        if self.delay_phase.load(Ordering::SeqCst) == 2 {
            std::thread::sleep(Duration::from_millis(1100));
        }
        // Independent test owner only; never a production platform assertion.
        if self.authorized.load(Ordering::SeqCst) && self.completion.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(MediaError::new(
                "forbidden",
                "夹具独立完成证明未确认或已撤销",
            ))
        }
    }
    fn settle(
        &mut self,
        record: &MediaDeliveryRecord,
        receipt: &MediaConnectorReceipt,
    ) -> Result<(), MediaError> {
        if self.delay_phase.load(Ordering::SeqCst) == 3 {
            std::thread::sleep(Duration::from_millis(1100));
        }
        let document = serde_json::to_value(self.store.media_delivery_state().unwrap()).unwrap();
        assert_eq!(
            document["records"][&record.id]["receipt"]["requestFingerprint"],
            receipt.request_fingerprint
        );
        assert_eq!(
            document["records"][&record.id]["revision"], record.revision,
            "完整回执必须先耐久，后结算"
        );
        assert_ne!(
            document["records"][&record.id]["state"], "published",
            "结算前不发布成功"
        );
        if self.settled.lock().insert(record.fingerprint.clone()) {
            self.settlements.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}
struct Connector {
    project: String,
    session: String,
    sends: AtomicUsize,
    observations: AtomicUsize,
    mode: AtomicUsize,
    cancels: AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    before_return: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    on_descriptor: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl Connector {
    fn new(session: &crate::types::Session) -> Arc<Self> {
        Arc::new(Self {
            project: session.workspace.clone().unwrap(),
            session: session.id.clone(),
            sends: AtomicUsize::new(0),
            observations: AtomicUsize::new(0),
            mode: AtomicUsize::new(0),
            cancels: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            before_return: parking_lot::Mutex::new(None),
            on_descriptor: parking_lot::Mutex::new(None),
        })
    }
    fn receipt(record: &MediaDeliveryRecord) -> MediaConnectorReceipt {
        MediaConnectorReceipt {
            delivery_id: record.id.clone(),
            request_id: record.request_id.clone(),
            request_fingerprint: record.fingerprint.clone(),
            connector_id: record.connector_id.clone(),
            account_ref: record.account_ref.clone(),
            target_ref: record.target_ref.clone(),
            action: record.action,
            artifact_sha256: record.artifact.sha256.clone(),
            remote_id: "fixture-post".into(),
            activity_complete: true,
        }
    }
}
#[async_trait::async_trait]
impl MediaConnector for Connector {
    fn descriptor(&self) -> MediaConnectorDescriptor {
        let hook = self.on_descriptor.lock().take();
        if let Some(hook) = hook {
            hook();
        }
        MediaConnectorDescriptor {
            id: "fixture".into(),
            binding_fingerprint: "1".repeat(64),
            display_name: "内存夹具，不是实际平台".into(),
            project_root: self.project.clone(),
            sessions: [self.session.clone()].into_iter().collect(),
            actions: [MediaAction::Publish].into_iter().collect(),
            targets: vec![MediaConnectorTarget {
                account_ref: "account".into(),
                target_ref: "target".into(),
            }],
            status: "ready".into(),
        }
    }
    async fn dispatch(
        &self,
        record: &MediaDeliveryRecord,
        bytes: &[u8],
    ) -> Result<MediaConnectorReceipt, MediaError> {
        assert_eq!(digest(bytes), record.artifact.sha256);
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        match self.mode.load(Ordering::SeqCst) {
            1 => return Err(MediaError::unknown(Some(&record.request_id))),
            2 => self.release.notified().await,
            3 => {
                let mut forged = Self::receipt(record);
                forged.request_fingerprint = "0".repeat(64);
                return Ok(forged);
            }
            4 => std::thread::sleep(Duration::from_millis(1100)),
            _ => {}
        }
        let hook = self.before_return.lock().take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(Self::receipt(record))
    }
    async fn observe(
        &self,
        record: &MediaDeliveryRecord,
    ) -> Result<MediaConnectorObservation, MediaError> {
        self.observations.fetch_add(1, Ordering::SeqCst);
        if self.mode.load(Ordering::SeqCst) == 7 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        if self.mode.load(Ordering::SeqCst) == 5 {
            std::thread::sleep(Duration::from_millis(1100));
        }
        let mut receipt = Self::receipt(record);
        if self.mode.load(Ordering::SeqCst) == 6 {
            receipt.remote_id = "different-remote".into();
        }
        let hook = self.before_return.lock().take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(MediaConnectorObservation::Confirmed(receipt))
    }
    async fn request_cancel(&self, _: &MediaDeliveryRecord) -> Result<(), MediaError> {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        Ok(()) // request acceptance is not a completion proof
    }
}
struct Rig {
    root: std::path::PathBuf,
    store: Arc<crate::store::Store>,
    session: crate::types::Session,
    service: Arc<MediaDeliveryService>,
    connector: Arc<Connector>,
    owner: Arc<Owner>,
    artifact: MediaArtifact,
}
impl Rig {
    fn new(register: bool) -> Self {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("media-{}", crate::types::new_id()));
        std::fs::create_dir_all(root.join("workspace/.exmachina/outbox")).unwrap();
        let store = Arc::new(crate::store::Store::open(root.join("data")).unwrap());
        let workspace = root
            .join("workspace")
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let session = store
            .create_session_in("media fixture", "default", Some(workspace))
            .unwrap();
        std::fs::write(
            root.join("workspace/.exmachina/outbox/result.txt"),
            b"isolated artifact",
        )
        .unwrap();
        let artifact = inspect(
            &session,
            Some("task-one".into()),
            ".exmachina/outbox/result.txt",
            "file",
        )
        .unwrap()
        .0;
        let service = Arc::new(MediaDeliveryService::open(store.clone()));
        service.begin_task(&session.id, "task-one");
        let connector = Connector::new(&session);
        let owner = Arc::new(Owner {
            authorized: Arc::new(AtomicBool::new(true)),
            settlements: Arc::new(AtomicUsize::new(0)),
            completion: Arc::new(AtomicBool::new(true)),
            delay_phase: Arc::new(AtomicUsize::new(0)),
            on_published: Arc::new(parking_lot::Mutex::new(None)),
            store: store.clone(),
            settled: Arc::new(parking_lot::Mutex::new(std::collections::BTreeSet::new())),
        });
        if register {
            service
                .register_connector(connector.clone(), owner.clone())
                .unwrap();
        }
        Self {
            root,
            store,
            session,
            service,
            connector,
            owner,
            artifact,
        }
    }
    fn propose(&self) -> MediaDeliveryRecord {
        self.service
            .propose(
                &self.session,
                self.artifact.clone(),
                MediaDeliveryInput {
                    request_id: "explicit-request".into(),
                    task_id: "task-one".into(),
                    path: self.artifact.path.clone(),
                    connector_id: "fixture".into(),
                    account_ref: "account".into(),
                    target_ref: "target".into(),
                    action: MediaAction::Publish,
                    caption: "local fixture".into(),
                },
            )
            .unwrap()
    }
    fn approve(&self, record: &MediaDeliveryRecord) -> MediaDeliveryRecord {
        self.service
            .decide(
                &self.session,
                &record.id,
                record.revision,
                &record.fingerprint,
                "local-fixture-owner",
                MediaDecision::Approve,
            )
            .unwrap()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(unix)]
#[path = "source_binding_tests.rs"]
mod source_binding_tests;

#[path = "loopback_tests.rs"]
mod loopback_tests;

#[path = "format_confirmation_tests.rs"]
mod format_confirmation_tests;

#[cfg(unix)]
#[tokio::test]
async fn 默认待确认_精确确认后只发一次并保存完整回执() {
    let rig = Rig::new(true);
    let pending = rig.propose();
    assert_eq!(pending.state, MediaDeliveryState::AwaitingUserConfirmation);
    assert!(rig
        .service
        .dispatch(&rig.session, &pending.id, pending.revision)
        .await
        .is_err());
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
    let approved = rig.approve(&pending);
    let published = rig
        .service
        .dispatch(&rig.session, &approved.id, approved.revision)
        .await
        .unwrap();
    assert_eq!(published.state, MediaDeliveryState::Published);
    assert_eq!(published.revision, approved.revision + 3);
    assert_eq!(
        published.receipt.unwrap().request_fingerprint,
        pending.fingerprint
    );
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
    assert!(rig
        .service
        .dispatch(&rig.session, &approved.id, approved.revision)
        .await
        .is_err());
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn 缺连接器阻塞_没有宿主回退或虚构成功() {
    let rig = Rig::new(false);
    let approved = rig.approve(&rig.propose());
    assert_eq!(
        rig.service
            .dispatch(&rig.session, &approved.id, approved.revision)
            .await
            .unwrap_err()
            .code,
        "blocked"
    );
    assert_eq!(
        rig.service.list(&rig.session.id).unwrap()[0].state,
        MediaDeliveryState::Blocked
    );
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn 产物变化和撤权均在外发前拒绝_不花结算凭证() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    std::fs::write(
        rig.root.join("workspace/.exmachina/outbox/result.txt"),
        b"changed bytes",
    )
    .unwrap();
    assert_eq!(
        rig.service
            .dispatch(&rig.session, &approved.id, approved.revision)
            .await
            .unwrap_err()
            .code,
        "conflict"
    );
    std::fs::write(
        rig.root.join("workspace/.exmachina/outbox/result.txt"),
        b"isolated artifact",
    )
    .unwrap();
    rig.owner.authorized.store(false, Ordering::SeqCst);
    assert_eq!(
        rig.service
            .dispatch(&rig.session, &approved.id, approved.revision)
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn 超时未知只准观察_新根与取消回执不能清除屏障() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    rig.connector.mode.store(1, Ordering::SeqCst);
    assert!(
        rig.service
            .dispatch(&rig.session, &approved.id, approved.revision)
            .await
            .unwrap_err()
            .commit_unconfirmed
    );
    rig.service.begin_task(&rig.session.id, "task-two");
    assert_eq!(
        rig.service.list(&rig.session.id).unwrap()[0].state,
        MediaDeliveryState::NeedsVerification
    );
    let verified = rig
        .service
        .verify(&rig.session, &approved.id)
        .await
        .unwrap();
    assert_eq!(verified.state, MediaDeliveryState::Published);
    assert_eq!(rig.service.status(&rig.session.id)["admissionClosed"], true);
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
    assert_eq!(rig.connector.observations.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn 停止原会话中断发送future_迟到回执不能结算或成功() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    rig.connector.mode.store(2, Ordering::SeqCst);
    let service = rig.service.clone();
    let session = rig.session.clone();
    let id = approved.id.clone();
    let send =
        tokio::spawn(async move { service.dispatch(&session, &id, approved.revision).await });
    rig.connector.entered.notified().await;
    rig.service.stop_session(&rig.session.id);
    assert_eq!(
        rig.service
            .verify(&rig.session, &approved.id)
            .await
            .unwrap_err()
            .code,
        "conflict",
        "原发送future的未知清理尚未退出时，不允许核验发布一个可能被旧guard覆盖的新结果"
    );
    assert_eq!(rig.connector.observations.load(Ordering::SeqCst), 0);
    rig.connector.release.notify_one();
    assert!(send.await.unwrap().unwrap_err().commit_unconfirmed);
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 0);
    assert_eq!(
        rig.service.list(&rig.session.id).unwrap()[0].state,
        MediaDeliveryState::NeedsVerification
    );
}

#[cfg(unix)]
#[tokio::test]
async fn 丢弃future和伪造请求摘要都保留未知且不复用免确认() {
    let rig = Rig::new(true);
    let pending = rig.propose();
    let approved = rig
        .service
        .decide(
            &rig.session,
            &pending.id,
            pending.revision,
            &pending.fingerprint,
            "local-fixture-owner",
            MediaDecision::WaiveForThisTask,
        )
        .unwrap();
    rig.connector.mode.store(2, Ordering::SeqCst);
    assert!(tokio::time::timeout(
        Duration::from_millis(10),
        rig.service
            .dispatch(&rig.session, &approved.id, approved.revision)
    )
    .await
    .is_err());
    assert_eq!(
        rig.service.list(&rig.session.id).unwrap()[0].state,
        MediaDeliveryState::NeedsVerification
    );
    assert!(rig
        .service
        .decide(
            &rig.session,
            &approved.id,
            approved.revision,
            &approved.fingerprint,
            "local-fixture-owner",
            MediaDecision::Approve
        )
        .is_err());
    let other = Rig::new(true);
    other.connector.mode.store(3, Ordering::SeqCst);
    let approved = other.approve(&other.propose());
    assert!(
        other
            .service
            .dispatch(&other.session, &approved.id, approved.revision)
            .await
            .unwrap_err()
            .commit_unconfirmed
    );
    assert_eq!(other.owner.settlements.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
#[test]
fn 文件归属_符号链接_魔数_完整日志和重开都保守处理() {
    let rig = Rig::new(true);
    std::os::unix::fs::symlink(
        "result.txt",
        rig.root.join("workspace/.exmachina/outbox/alias.txt"),
    )
    .unwrap();
    assert!(inspect(&rig.session, None, ".exmachina/outbox/alias.txt", "file").is_err());
    std::fs::write(
        rig.root.join("workspace/.exmachina/outbox/fake.png"),
        b"not image",
    )
    .unwrap();
    assert!(inspect(&rig.session, None, ".exmachina/outbox/fake.png", "image").is_err());
    assert!(inspect(
        &rig.session,
        None,
        "https://fake.invalid/image.png",
        "image"
    )
    .is_err());
    assert!(rig.service.list("other-session").unwrap().is_empty());
    let approved = rig.approve(&rig.propose());
    let second = MediaDeliveryService::open(rig.store.clone());
    assert_eq!(second.status(&rig.session.id)["exclusiveOwner"], false);
    assert!(second
        .decide(
            &rig.session,
            &approved.id,
            approved.revision,
            &approved.fingerprint,
            "local-fixture-owner",
            MediaDecision::Approve
        )
        .is_err());
}

#[cfg(unix)]
#[test]
fn pdf尾标和类型摘要必须真实匹配_伪造尾标不登记() {
    let rig = Rig::new(true);
    let good = rig.root.join("workspace/.exmachina/outbox/report.pdf");
    std::fs::write(&good, b"%PDF-1.7\nfixture\n%%EOF\n").unwrap();
    let artifact = inspect(
        &rig.session,
        Some("task-one".into()),
        ".exmachina/outbox/report.pdf",
        "document",
    )
    .unwrap()
    .0;
    assert_eq!(artifact.kind, MediaKind::Document);
    assert_eq!(artifact.mime_type, "application/pdf");
    std::fs::write(&good, b"%PDF-1.7\nfixture\nFOE%%\n").unwrap();
    assert!(inspect(
        &rig.session,
        Some("task-one".into()),
        ".exmachina/outbox/report.pdf",
        "document"
    )
    .is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn 连接器自报完成不能结算_先耐久回执再独立核验且不重发() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    rig.owner.completion.store(false, Ordering::SeqCst);
    assert!(
        rig.service
            .dispatch(&rig.session, &approved.id, approved.revision)
            .await
            .unwrap_err()
            .commit_unconfirmed
    );
    let unknown = rig.service.list(&rig.session.id).unwrap().remove(0);
    assert_eq!(unknown.state, MediaDeliveryState::NeedsVerification);
    assert!(unknown.receipt.is_some());
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 0);
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
    rig.owner.completion.store(true, Ordering::SeqCst);
    assert_eq!(
        rig.service
            .verify(&rig.session, &unknown.id)
            .await
            .unwrap()
            .state,
        MediaDeliveryState::Published
    );
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
    assert_eq!(rig.service.status(&rig.session.id)["admissionClosed"], true);
}

#[cfg(unix)]
#[tokio::test]
async fn 连接器替换中断原发送_相同描述也不能沿用旧登记revision() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    rig.connector.mode.store(2, Ordering::SeqCst);
    let service = rig.service.clone();
    let session = rig.session.clone();
    let id = approved.id.clone();
    let sending =
        tokio::spawn(async move { service.dispatch(&session, &id, approved.revision).await });
    rig.connector.entered.notified().await;
    rig.service
        .register_connector(rig.connector.clone(), rig.owner.clone())
        .unwrap();
    rig.connector.release.notify_one();
    assert!(sending.await.unwrap().unwrap_err().commit_unconfirmed);
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 0);
    assert_eq!(
        rig.service.list(&rig.session.id).unwrap()[0].state,
        MediaDeliveryState::NeedsVerification
    );
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[test]
fn 异根过时批准只留历史且损坏确认不能被当作可读状态() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    let original = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
    for index in 0..4 {
        let root = rig.root.join(format!("reopen-{index}"));
        let store = Arc::new(crate::store::Store::open(&root).unwrap());
        // 本夹具先按独占新目录协议初始化，再离线注入历史账本；不绕过owner创建契约。
        let initialized = MediaDeliveryService::open(store.clone());
        assert_eq!(initialized.status(&rig.session.id)["exclusiveOwner"], true);
        drop(initialized);
        let mut document = original.clone();
        match index {
            1 => document["records"][&approved.id]["decision"] = serde_json::Value::Null,
            2 => {
                document["records"][&approved.id]["decision"]["fingerprint"] =
                    serde_json::json!("0".repeat(64))
            }
            3 => document["records"][&approved.id]["attempts"] = serde_json::json!(1),
            _ => {}
        }
        crate::fsdb::FsDb::open(&root)
            .unwrap()
            .put_durable("media_delivery", "state", &document)
            .unwrap();
        let reopened = MediaDeliveryService::open(store);
        if index == 0 {
            let records = reopened.list(&rig.session.id).unwrap();
            assert_eq!(records[0].state, MediaDeliveryState::Approved);
            assert!(
                records[0].decision.is_some(),
                "来源不可核验的旧裁决只保留历史，不抹除"
            );
            assert_eq!(reopened.status(&rig.session.id)["taskStopped"], true);
            assert!(reopened
                .decide(
                    &rig.session,
                    &approved.id,
                    records[0].revision,
                    &approved.fingerprint,
                    "fixture",
                    MediaDecision::Approve
                )
                .is_err());
        } else {
            assert!(reopened.list(&rig.session.id).is_err());
            assert_eq!(reopened.status(&rig.session.id)["admissionClosed"], true);
        }
    }
}

#[cfg(unix)]
#[test]
fn 提案入口复用完整产物和正文边界_不接受伪造或控制字符字段() {
    for case in 0..8 {
        let rig = Rig::new(false);
        let mut artifact = rig.artifact.clone();
        let mut caption = "local fixture".to_string();
        match case {
            0 => caption.push('\n'),
            1 => artifact.project_root = "relative/workspace".into(),
            2 => artifact.validation.clear(),
            3 => artifact.id = "not-an-artifact-digest".into(),
            4 => {
                artifact.sha256 = "0".repeat(64);
                artifact.id = digest(
                    &serde_json::to_vec(&(
                        &artifact.source_session,
                        &artifact.task_id,
                        &artifact.project_root,
                        &artifact.path,
                        &artifact.sha256,
                    ))
                    .expect("伪造摘要仍可计算身份"),
                );
            }
            5 => caption.push('\u{7f}'),
            6 => caption.push('\u{85}'),
            7 => caption = "界".repeat(2731),
            _ => unreachable!(),
        }
        let result = rig.service.propose(
            &rig.session,
            artifact,
            MediaDeliveryInput {
                request_id: format!("invalid-{case}"),
                task_id: "task-one".into(),
                path: rig.artifact.path.clone(),
                connector_id: "fixture".into(),
                account_ref: "account".into(),
                target_ref: "target".into(),
                action: MediaAction::Publish,
                caption,
            },
        );
        assert!(result.is_err(), "损坏媒体字段不应进入媒体账本: case={case}");
        assert!(rig.service.list(&rig.session.id).unwrap().is_empty());
    }
}

#[cfg(unix)]
#[test]
fn 空说明与完整_utf8字节上限不被误拒() {
    for caption in [
        String::new(),
        format!("{}ab", "界".repeat(2730)),
        "😀".repeat(2048),
    ] {
        let rig = Rig::new(false);
        let record = rig
            .service
            .propose(
                &rig.session,
                rig.artifact.clone(),
                MediaDeliveryInput {
                    request_id: "caption-boundary".into(),
                    task_id: "task-one".into(),
                    path: rig.artifact.path.clone(),
                    connector_id: "fixture".into(),
                    account_ref: "account".into(),
                    target_ref: "target".into(),
                    action: MediaAction::Publish,
                    caption: caption.clone(),
                },
            )
            .unwrap();
        assert_eq!(record.caption, caption);
        assert_eq!(record.state, MediaDeliveryState::AwaitingUserConfirmation);
        assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
    }
}

#[cfg(unix)]
#[test]
fn 提案_幂等提案和确认均复核原会话来源_失效不修改媒体账本() {
    for phase in ["propose", "duplicate", "decide"] {
        for fault in [
            "retired",
            "archived",
            "created",
            "group",
            "partition",
            "member",
            "collaboration",
            "project",
        ] {
            let rig = Rig::new(true);
            let record = (phase != "propose").then(|| rig.propose());
            let before = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
            let mut changed = rig.session.clone();
            match fault {
                "retired" => rig.store.delete_session(&rig.session.id).unwrap(),
                "archived" => changed.archived_at = Some(crate::types::now_iso()),
                "created" => changed.created_at.push_str("-replacement"),
                "group" => changed.group_id = "another-group".into(),
                "partition" => changed.memory_partition = Some("another-partition".into()),
                "member" => changed.parent_session = Some("another-parent".into()),
                "collaboration" => changed.collaboration_id = Some("another-room".into()),
                _ => changed.workspace = None,
            }
            // 即使同一会话ID被重新插入，退役墓碑也不能恢复旧提案权。
            if fault == "retired" {
                assert!(rig.store.insert_session(&changed).is_err());
                crate::fsdb::FsDb::open(rig.store.root())
                    .unwrap()
                    .put("sessions", &changed.id, &changed)
                    .unwrap();
            } else {
                rig.store.insert_session(&changed).unwrap();
            }
            let result = if phase == "decide" {
                let record = record.as_ref().unwrap();
                rig.service.decide(
                    &rig.session,
                    &record.id,
                    record.revision,
                    &record.fingerprint,
                    "owner",
                    MediaDecision::Approve,
                )
            } else {
                rig.service.propose(
                    &rig.session,
                    rig.artifact.clone(),
                    MediaDeliveryInput {
                        request_id: "explicit-request".into(),
                        task_id: "task-one".into(),
                        path: rig.artifact.path.clone(),
                        connector_id: "fixture".into(),
                        account_ref: "account".into(),
                        target_ref: "target".into(),
                        action: MediaAction::Publish,
                        caption: "local fixture".into(),
                    },
                )
            };
            assert_eq!(result.unwrap_err().code, "not_found", "{phase}: {fault}");
            assert_eq!(
                serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap(),
                before,
                "{phase}: {fault}"
            );
            assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
        }
    }
}

#[cfg(unix)]
#[test]
fn 已发送快照不能缺少冻结连接器登记_损坏重开保留原账本() {
    let rig = Rig::new(false);
    let record = rig.approve(&rig.propose());
    let mut document = serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
    document["records"][&record.id]["state"] = serde_json::json!("needs_verification");
    document["records"][&record.id]["attempts"] = serde_json::json!(1);
    assert_eq!(document["records"][&record.id]["connectorRevision"], 0);
    let root = rig.root.join("invalid-sent-data");
    let store = Arc::new(crate::store::Store::open(&root).unwrap());
    let owner = store
        .acquire_service_owner(crate::store::ServiceOwner::MediaDelivery)
        .unwrap();
    owner
        .replace("state.json", &document, 8 * 1024 * 1024)
        .unwrap();
    drop(owner);
    let path = root.join("media_delivery/state.json");
    let before = std::fs::read(&path).unwrap();
    let reopened = MediaDeliveryService::open(store);
    assert!(reopened.list(&rig.session.id).is_err());
    assert!(
        reopened.list("other-session").is_err(),
        "整本损坏不能伪造其他会话的空清单"
    );
    assert_eq!(reopened.status(&rig.session.id)["admissionClosed"], true);
    assert_eq!(
        std::fs::read(path).unwrap(),
        before,
        "不自动修复或丢弃未知发送证据"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn 媒体原截止覆盖资源预留_非让出发送_完成证明和结算() {
    for phase in 0..4 {
        let rig = Rig::new(true);
        let approved = rig.approve(&rig.propose());
        if phase == 0 {
            rig.connector.mode.store(4, Ordering::SeqCst);
        } else {
            rig.owner.delay_phase.store(phase, Ordering::SeqCst);
        }
        let error = rig
            .service
            .dispatch_until(
                &rig.session,
                &approved.id,
                approved.revision,
                tokio::time::Instant::now() + Duration::from_millis(1000),
            )
            .await
            .unwrap_err();
        let record = rig.service.list(&rig.session.id).unwrap().remove(0);
        assert_ne!(record.state, MediaDeliveryState::Published);
        if phase == 1 {
            assert_eq!(error.code, "timeout");
            assert_eq!(record.attempts, 0);
            assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 0);
        } else {
            assert!(error.commit_unconfirmed);
            assert_eq!(record.attempts, 1);
            assert_eq!(record.state, MediaDeliveryState::NeedsVerification);
            assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
            assert!(rig
                .service
                .dispatch(&rig.session, &approved.id, approved.revision)
                .await
                .is_err());
        }
        assert_eq!(
            rig.owner.settlements.load(Ordering::SeqCst),
            usize::from(phase == 3)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn 非让出式迟到核验或另一远端回执不能覆盖原耐久证据() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    rig.owner.completion.store(false, Ordering::SeqCst);
    assert!(rig
        .service
        .dispatch(&rig.session, &approved.id, approved.revision)
        .await
        .is_err());
    let before = rig.service.list(&rig.session.id).unwrap().remove(0);
    rig.owner.completion.store(true, Ordering::SeqCst);
    for mode in [5, 6] {
        rig.connector.mode.store(mode, Ordering::SeqCst);
        assert!(
            rig.service
                .verify_until(
                    &rig.session,
                    &approved.id,
                    tokio::time::Instant::now() + Duration::from_millis(1000)
                )
                .await
                .unwrap_err()
                .commit_unconfirmed
        );
        let after = rig.service.list(&rig.session.id).unwrap().remove(0);
        assert!(after.revision >= before.revision);
        assert_eq!(after.receipt, before.receipt);
        assert_eq!(after.state, MediaDeliveryState::NeedsVerification);
        assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 0);
    }
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn 发送和核验均持有原lease跨结果审计_失败或迟到不留发布成功() {
    for verify in [false, true] {
        for failure in ["audit", "deadline", "revoke", "stop"] {
            let rig = Rig::new(true);
            let approved = rig.approve(&rig.propose());
            if verify {
                rig.owner.completion.store(false, Ordering::SeqCst);
                assert!(rig
                    .service
                    .dispatch(&rig.session, &approved.id, approved.revision)
                    .await
                    .is_err());
                rig.owner.completion.store(true, Ordering::SeqCst);
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
            let finish = |record: &MediaDeliveryRecord| {
                assert_eq!(record.state, MediaDeliveryState::Published);
                let stored = rig.service.list(&rig.session.id).unwrap().remove(0);
                assert_ne!(
                    stored.state,
                    MediaDeliveryState::Published,
                    "结果审计完成前不在清单发布成功"
                );
                assert_eq!(stored.revision + 1, record.revision);
                let durable =
                    serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
                assert_ne!(
                    durable["records"][&record.id]["state"], "published",
                    "进程在审计期间退出仍从在途/未知态恢复"
                );
                assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
                match failure {
                    "audit" => {
                        // 实际审计目录故障，不用成功返回的替身掩盖fsync错误。
                        std::fs::write(rig.root.join("data/media_audit"), b"not-a-directory")
                            .unwrap();
                        rig.service.audit(
                            &rig.session.id,
                            &serde_json::json!({"phase":"result","deliveryId":record.id}),
                        )?;
                    }
                    "deadline" => std::thread::sleep(
                        deadline.saturating_duration_since(tokio::time::Instant::now())
                            + Duration::from_millis(5),
                    ),
                    "revoke" => rig.owner.authorized.store(false, Ordering::SeqCst),
                    "stop" => rig.service.stop_session(&rig.session.id),
                    _ => unreachable!(),
                }
                Ok(())
            };
            let result = if verify {
                rig.service
                    .verify_audited_until(&rig.session, &approved.id, deadline, finish, |_| Ok(()))
                    .await
            } else {
                rig.service
                    .dispatch_audited_until(
                        &rig.session,
                        &approved.id,
                        approved.revision,
                        deadline,
                        finish,
                        |_| Ok(()),
                    )
                    .await
            };
            assert!(result.unwrap_err().commit_unconfirmed, "{verify} {failure}");
            let record = rig.service.list(&rig.session.id).unwrap().remove(0);
            assert_eq!(
                record.state,
                MediaDeliveryState::NeedsVerification,
                "{verify} {failure}"
            );
            assert!(record.receipt.is_some());
            assert_eq!(record.attempts, 1);
            assert_eq!(rig.service.status(&rig.session.id)["admissionClosed"], true);
            assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
            assert_eq!(
                rig.owner.settlements.load(Ordering::SeqCst),
                1,
                "未知不能退款或重复结算"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn 已存在服务目录丢失账本不能被当作空安装() {
    let root = std::path::PathBuf::from("/tmp/opencode")
        .join(format!("media-missing-{}", crate::types::new_id()));
    let store = Arc::new(crate::store::Store::open(&root).unwrap());
    let service = MediaDeliveryService::open(store.clone());
    service.begin_task("original", "task");
    assert_eq!(service.status("original")["exclusiveOwner"], true);
    assert_eq!(service.status("original")["readable"], true);
    // 释放原写句柄后显式重开；目录和owner锁文件仍存在。
    drop(service);
    std::fs::remove_file(root.join("media_delivery/state.json")).unwrap();
    let reopened = MediaDeliveryService::open(store.clone());
    assert_eq!(
        reopened.status("original")["exclusiveOwner"],
        false,
        "缺少原账本句柄不能取得完整服务owner"
    );
    assert!(reopened.list("original").unwrap_err().commit_unconfirmed);
    assert_eq!(reopened.status("original")["readable"], false);
    assert!(
        !root.join("media_delivery/state.json").exists(),
        "不能自动重建丢失账本"
    );
    drop(reopened);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn 同一原请求的核验串行且丢弃后可只读重查_不再发送或重复结算() {
    let rig = Rig::new(true);
    let approved = rig.approve(&rig.propose());
    rig.connector.mode.store(1, Ordering::SeqCst);
    assert!(
        rig.service
            .dispatch(&rig.session, &approved.id, approved.revision)
            .await
            .unwrap_err()
            .commit_unconfirmed
    );
    rig.connector.mode.store(7, Ordering::SeqCst);
    let service = rig.service.clone();
    let session = rig.session.clone();
    let id = approved.id.clone();
    let first = tokio::spawn(async move { service.verify(&session, &id).await });
    rig.connector.entered.notified().await;
    // Consume the stored dispatch notification, if it arrived before the
    // observer was polled, by synchronizing on an explicit observer entry.
    if rig.connector.observations.load(Ordering::SeqCst) == 0 {
        rig.connector.entered.notified().await;
    }
    assert_eq!(
        rig.service
            .verify(&rig.session, &approved.id)
            .await
            .unwrap_err()
            .code,
        "conflict"
    );
    assert_eq!(rig.connector.observations.load(Ordering::SeqCst), 1);
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    rig.connector.mode.store(0, Ordering::SeqCst);
    let verified = rig
        .service
        .verify(&rig.session, &approved.id)
        .await
        .unwrap();
    assert_eq!(verified.state, MediaDeliveryState::Published);
    assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
    assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
    assert_eq!(rig.service.status(&rig.session.id)["admissionClosed"], true);
}

#[cfg(unix)]
#[tokio::test]
async fn 结果事件仍受原lease_截止_停止和重登记约束() {
    for verify in [false, true] {
        for failure in [
            "event", "deadline", "revoke", "stop", "rebind", "retire", "project",
        ] {
            let rig = Rig::new(true);
            let approved = rig.approve(&rig.propose());
            if verify {
                rig.owner.completion.store(false, Ordering::SeqCst);
                assert!(rig
                    .service
                    .dispatch(&rig.session, &approved.id, approved.revision)
                    .await
                    .is_err());
                rig.owner.completion.store(true, Ordering::SeqCst);
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
            let notify = |record: &MediaDeliveryRecord| {
                assert_eq!(record.state, MediaDeliveryState::Published);
                assert_ne!(
                    rig.service.list(&rig.session.id).unwrap()[0].state,
                    MediaDeliveryState::Published,
                    "事件投影仍是发布候选，不能在通知尚未返回时抢先展示成功"
                );
                assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
                match failure {
                    "event" => return Err(MediaError::new("internal", "隔离事件写入故障")),
                    "deadline" => std::thread::sleep(
                        deadline.saturating_duration_since(tokio::time::Instant::now())
                            + Duration::from_millis(5),
                    ),
                    "revoke" => rig.owner.authorized.store(false, Ordering::SeqCst),
                    "stop" => rig.service.stop_session(&rig.session.id),
                    "rebind" => rig
                        .service
                        .register_connector(rig.connector.clone(), rig.owner.clone())
                        .unwrap(),
                    "retire" => rig.store.delete_session(&rig.session.id).unwrap(),
                    "project" => {
                        let mut session = rig.session.clone();
                        session.workspace = Some("/different-frozen-project".into());
                        rig.store.insert_session(&session).unwrap();
                    }
                    _ => unreachable!(),
                }
                Ok(())
            };
            let result = if verify {
                rig.service
                    .verify_audited_until(&rig.session, &approved.id, deadline, |_| Ok(()), notify)
                    .await
            } else {
                rig.service
                    .dispatch_audited_until(
                        &rig.session,
                        &approved.id,
                        approved.revision,
                        deadline,
                        |_| Ok(()),
                        notify,
                    )
                    .await
            };
            let error = result.unwrap_err();
            assert!(error.commit_unconfirmed, "{verify} {failure}");
            assert_eq!(
                error.request_id.as_deref(),
                Some(approved.request_id.as_str())
            );
            let latest = rig.service.list(&rig.session.id).unwrap().remove(0);
            assert_eq!(
                latest.state,
                MediaDeliveryState::NeedsVerification,
                "{verify} {failure}"
            );
            assert!(latest.receipt.is_some());
            assert_eq!(latest.attempts, 1);
            assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
            assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn 发送后停止或重绑仍保留完整匹配回执但不能结算或发布() {
    for rebind in [false, true] {
        let rig = Rig::new(true);
        let record = rig.approve(&rig.propose());
        let service = rig.service.clone();
        let session = rig.session.id.clone();
        let connector = rig.connector.clone();
        let owner = rig.owner.clone();
        *rig.connector.before_return.lock() = Some(Box::new(move || {
            if rebind {
                service.register_connector(connector, owner).unwrap();
            } else {
                service.stop_session(&session);
            }
        }));
        let receipt = Connector::receipt(&record);
        assert!(
            rig.service
                .dispatch(&rig.session, &record.id, record.revision)
                .await
                .unwrap_err()
                .commit_unconfirmed
        );
        let latest = rig.service.list(&rig.session.id).unwrap().remove(0);
        assert_eq!(latest.state, MediaDeliveryState::NeedsVerification);
        assert_eq!(latest.receipt, Some(receipt));
        assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 0);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn 幂等提案与列表都遮罩最终发布候选_末次撤权不泄漏成功() {
    for verify in [false, true] {
        for revoke in [false, true] {
            let rig = Rig::new(true);
            let record = rig.approve(&rig.propose());
            if verify {
                rig.owner.completion.store(false, Ordering::SeqCst);
                assert!(rig
                    .service
                    .dispatch(&rig.session, &record.id, record.revision)
                    .await
                    .is_err());
                rig.owner.completion.store(true, Ordering::SeqCst);
            }
            let service = rig.service.clone();
            let session = rig.session.clone();
            let artifact = rig.artifact.clone();
            let authorized = rig.owner.authorized.clone();
            let checks = Arc::new(AtomicUsize::new(0));
            let checked = checks.clone();
            *rig.owner.on_published.lock() = Some(Box::new(move |candidate| {
                assert_eq!(candidate.state, MediaDeliveryState::Published);
                let duplicate = service
                    .propose(
                        &session,
                        artifact.clone(),
                        MediaDeliveryInput {
                            request_id: "explicit-request".into(),
                            task_id: "task-one".into(),
                            path: artifact.path.clone(),
                            connector_id: "fixture".into(),
                            account_ref: "account".into(),
                            target_ref: "target".into(),
                            action: MediaAction::Publish,
                            caption: "local fixture".into(),
                        },
                    )
                    .unwrap();
                for shown in [duplicate, service.list(&session.id).unwrap().remove(0)] {
                    assert_eq!(shown.state, MediaDeliveryState::NeedsVerification);
                    assert_eq!(shown.obstacle.as_deref(), Some("publication_in_progress"));
                    assert!(shown.receipt.is_some());
                    assert_eq!(shown.revision, candidate.revision);
                }
                checked.fetch_add(1, Ordering::SeqCst);
                if revoke {
                    authorized.store(false, Ordering::SeqCst);
                }
            }));
            let result = if verify {
                rig.service.verify(&rig.session, &record.id).await
            } else {
                rig.service
                    .dispatch(&rig.session, &record.id, record.revision)
                    .await
            };
            assert_eq!(checks.load(Ordering::SeqCst), 1);
            if revoke {
                assert!(result.unwrap_err().commit_unconfirmed);
            } else {
                assert_eq!(result.unwrap().state, MediaDeliveryState::Published);
            }
            assert_eq!(
                rig.service.list(&rig.session.id).unwrap()[0].state,
                if revoke {
                    MediaDeliveryState::NeedsVerification
                } else {
                    MediaDeliveryState::Published
                }
            );
            assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
            assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn 发布复核中的耐久候选崩溃重开仍待核验_完整回执与原预留不重放() {
    for observation_only in [false, true] {
        let rig = Rig::new(true);
        let approved = rig.approve(&rig.propose());
        if observation_only {
            rig.connector.mode.store(1, Ordering::SeqCst);
            assert!(
                rig.service
                    .dispatch(&rig.session, &approved.id, approved.revision)
                    .await
                    .unwrap_err()
                    .commit_unconfirmed
            );
            rig.connector.mode.store(0, Ordering::SeqCst);
        }
        let captured = Arc::new(parking_lot::Mutex::new(None));
        let output = captured.clone();
        let store = rig.store.clone();
        *rig.owner.on_published.lock() = Some(Box::new(move |record| {
            let checkpoint = store.media_delivery_state().unwrap();
            let document = serde_json::to_value(&checkpoint).unwrap();
            assert_eq!(document["records"][&record.id]["state"], "published");
            assert!(document["publicationPending"]
                .as_array()
                .unwrap()
                .iter()
                .any(|id| id.as_str() == Some(record.id.as_str())));
            *output.lock() = Some(checkpoint);
        }));
        let published = if observation_only {
            rig.service
                .verify(&rig.session, &approved.id)
                .await
                .unwrap()
        } else {
            rig.service
                .dispatch(&rig.session, &approved.id, approved.revision)
                .await
                .unwrap()
        };
        let checkpoint = captured
            .lock()
            .take()
            .expect("最后发布复核必须已捕获耐久候选");
        let restored = Arc::new(crate::store::Store::open(rig.root.join("crash-data")).unwrap());
        restored.insert_session(&rig.session).unwrap();
        let owner = restored
            .acquire_service_owner(crate::store::ServiceOwner::MediaDelivery)
            .unwrap();
        restored.save_media_delivery_state(&checkpoint).unwrap();
        drop(owner);
        let reopened = Arc::new(MediaDeliveryService::open(restored));
        let shown = reopened.list(&rig.session.id).unwrap().remove(0);
        assert_eq!(shown.state, MediaDeliveryState::NeedsVerification);
        assert_eq!(
            shown.obstacle.as_deref(),
            Some("host_reopened_publication_unconfirmed")
        );
        assert_eq!(
            shown.receipt, published.receipt,
            "崩溃恢复保留完整回执，不清零已发生用量或释放未知预留"
        );
        assert_eq!(shown.attempts, 1);
        assert_eq!(reopened.status(&rig.session.id)["admissionClosed"], true);
        assert_eq!(
            reopened
                .dispatch(&rig.session, &shown.id, shown.revision)
                .await
                .unwrap_err()
                .code,
            "not_found",
            "只复制旧媒体账本到新根不能给旧请求重签当前Session来源代际"
        );
        assert!(reopened.list_bound(&rig.session).unwrap().is_empty());
        assert!(reopened.verify(&rig.session, &shown.id).await.is_err());
        assert_eq!(rig.connector.sends.load(Ordering::SeqCst), 1);
        assert_eq!(rig.owner.settlements.load(Ordering::SeqCst), 1);
        let final_document =
            serde_json::to_value(rig.store.media_delivery_state().unwrap()).unwrap();
        assert!(
            final_document.get("publicationPending").is_none(),
            "只有原宿主完成最终确认才清除候选标记"
        );
        assert_eq!(rig.propose().state, MediaDeliveryState::Published);
    }
}
