//! 未运行的纯故障夹具；真实PTY验收显式ignore，不连接模型、硬件或网络服务。
use super::*;
use std::cell::{Cell, RefCell};

#[test]
fn input超限在任何write前拒绝() {
    let calls = Cell::new(0);
    let result = write_pty_bounded(
        &vec![b'x'; PTY_MAX_INPUT_BYTES + 1],
        |_| {
            calls.set(calls.get() + 1);
            Ok(1)
        },
        |_| Ok(()),
        || Ok(PTY_INPUT_TIMEOUT),
    );
    let error = result.err().unwrap();
    assert_eq!(error.sent, 0);
    assert_eq!(calls.get(), 0);
    assert!(error.to_string().contains("未发送任何字节"));
}

#[test]
fn input_partial_wouldblock后只发送剩余字节_不回放前缀() {
    let slices = RefCell::new(Vec::<Vec<u8>>::new());
    let calls = Cell::new(0);
    let polls = Cell::new(0);
    let result = write_pty_bounded(
        b"abcdef",
        |part| {
            slices.borrow_mut().push(part.to_vec());
            let call = calls.get();
            calls.set(call + 1);
            match call {
                0 => Ok(2),
                1 => Err(io::ErrorKind::WouldBlock.into()),
                _ => Ok(part.len()),
            }
        },
        |left| {
            assert!(left <= PTY_IO_TICK);
            polls.set(polls.get() + 1);
            Ok(())
        },
        || Ok(PTY_INPUT_TIMEOUT),
    );
    assert_eq!(result.ok(), Some(6));
    assert_eq!(polls.get(), 1);
    assert_eq!(
        *slices.borrow(),
        vec![b"abcdef".to_vec(), b"cdef".to_vec(), b"cdef".to_vec()]
    );
}

#[test]
fn input_partial后cancel不伪成功也不发送剩余内容() {
    let checks = Cell::new(0);
    let writes = Cell::new(0);
    let result = write_pty_bounded(
        b"abcdef",
        |_| {
            writes.set(writes.get() + 1);
            Ok(2)
        },
        |_| Ok(()),
        || {
            checks.set(checks.get() + 1);
            if checks.get() > 1 {
                Err("cancelled".into())
            } else {
                Ok(PTY_INPUT_TIMEOUT)
            }
        },
    );
    let error = result.err().unwrap();
    assert_eq!(error.sent, 2);
    assert_eq!(writes.get(), 1);
    assert!(error.to_string().contains("2/6"));
    assert!(error.to_string().contains("不得自动重发"));
}

#[test]
fn input满缓冲或eintr或zero_write均有界且不报整段成功() {
    for fault in [
        io::ErrorKind::WouldBlock,
        io::ErrorKind::Interrupted,
        io::ErrorKind::WriteZero,
    ] {
        let checks = Cell::new(0);
        let writes = Cell::new(0);
        let result = write_pty_bounded(
            b"data",
            |_| {
                writes.set(writes.get() + 1);
                if fault == io::ErrorKind::WriteZero {
                    Ok(0)
                } else {
                    Err(fault.into())
                }
            },
            |_| Ok(()),
            || {
                checks.set(checks.get() + 1);
                Ok(if checks.get() >= 3 {
                    Duration::ZERO
                } else {
                    PTY_INPUT_TIMEOUT
                })
            },
        );
        assert_eq!(result.err().unwrap().sent, 0);
        assert!(writes.get() <= 2);
    }
}

#[test]
fn input最后一个字节后发现取消仍不是确认成功() {
    let checks = Cell::new(0);
    let result = write_pty_bounded(
        b"sent",
        |part| Ok(part.len()),
        |_| Ok(()),
        || {
            checks.set(checks.get() + 1);
            if checks.get() == 1 {
                Ok(PTY_INPUT_TIMEOUT)
            } else {
                Err("cancelled after last syscall".into())
            }
        },
    );
    let error = result.err().unwrap();
    assert_eq!(error.sent, 4);
    assert!(error.to_string().contains("4/4"));
}

#[test]
fn input预先取消未写任何字节_异常计数和poll错误均不得伪成功() {
    let calls = Cell::new(0);
    let cancelled = write_pty_bounded(
        b"data",
        |_| {
            calls.set(1);
            Ok(4)
        },
        |_| Ok(()),
        || Err("cancelled".into()),
    );
    assert_eq!(cancelled.err().unwrap().sent, 0);
    assert_eq!(calls.get(), 0);
    let bad_count = write_pty_bounded(b"data", |_| Ok(5), |_| Ok(()), || Ok(PTY_INPUT_TIMEOUT));
    assert_eq!(bad_count.err().unwrap().sent, 0);
    let poll_error = write_pty_bounded(
        b"data",
        |_| Err(io::ErrorKind::WouldBlock.into()),
        |_| Err(io::ErrorKind::BrokenPipe.into()),
        || Ok(PTY_INPUT_TIMEOUT),
    );
    assert_eq!(poll_error.err().unwrap().sent, 0);
}

#[test]
fn cleanup_deadlines独立于输出EOF_escapedholder与未reap有不同未知边界() {
    let now = tokio::time::Instant::now();
    let budget = PtyCleanupBudget::new(now);
    assert!(budget.expired(now, false, false, true).is_none());
    assert!(budget
        .expired(now + PTY_DRAIN_TIMEOUT, true, false, true)
        .unwrap()
        .contains("slave"));
    assert!(budget
        .expired(now + PTY_REAP_TIMEOUT, false, true, true)
        .unwrap()
        .contains("child"));
    assert!(budget
        .expired(now + PTY_REAP_TIMEOUT, true, true, false)
        .unwrap()
        .contains("输入"));
    assert!(PTY_REAP_TIMEOUT + PTY_INPUT_TIMEOUT + PTY_IO_TICK < STOP_TIMEOUT);
}

struct GatewayFixture {
    directory: PathBuf,
    workspace: PathBuf,
    store: Arc<Store>,
    gateway: ToolGateway,
    session: String,
}

impl GatewayFixture {
    fn new() -> Self {
        let directory =
            PathBuf::from("/tmp/opencode").join(format!("pty-boundary-{}", crate::types::new_id()));
        let workspace = directory.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let store = Arc::new(Store::open(directory.join("data")).unwrap());
        let session = store
            .create_session_in(
                "pty-boundary",
                "exmachina",
                Some(workspace.display().to_string()),
            )
            .unwrap()
            .id;
        let registry =
            Arc::new(crate::registry::LocalRegistry::new(directory.join("entities")).unwrap());
        let gateway = ToolGateway::new(
            &workspace,
            store.clone(),
            registry,
            tokio::sync::broadcast::channel(64).0,
            crate::config::SecurityConfig::default(),
        );
        Self {
            directory,
            workspace,
            store,
            gateway,
            session,
        }
    }

    fn row(&self, id: &str) -> BoundTerminalJob {
        crate::fsdb::FsDb::open(self.store.root())
            .unwrap()
            .get_bounded("terminal_jobs", id, 128 * 1024)
            .unwrap()
            .unwrap()
    }

    // 未来真实fixture走相同原request/binding/runner凭据，但不通过模型或动态工具计划。
    async fn launch(
        &self,
        command: &str,
        seconds: u64,
    ) -> (String, crate::round_trace::ToolCallRecord) {
        crate::round_trace::begin(&self.session);
        let call_id = format!("call-{}", crate::types::new_id());
        let mut action = crate::execution_actions::ActionGuard::begin(
            self.store.clone(),
            &self.session,
            &call_id,
            "terminal",
            crate::execution_actions::ActionEffect::MayWrite,
        )
        .unwrap();
        let args = serde_json::json!({"command":command,"background":true,"interactive":true,"timeout":seconds});
        let result = self
            .gateway
            .with_terminal_request_evidence(&self.session, &call_id, &args, async {
                self.gateway.start_interactive_at(
                    command,
                    &self.session,
                    Some(seconds),
                    self.workspace.clone(),
                    false,
                )
            })
            .await;
        action.finish(result.ok).unwrap();
        assert!(result.ok, "{}", result.error.unwrap_or_default());
        let id = result
            .output
            .split("taskId=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned();
        (
            id,
            crate::round_trace::ToolCallRecord {
                call_id,
                agent_id: "orchestrator".into(),
                tool: "terminal".into(),
                args,
                ok: true,
                duration_ms: 0,
                summary: "launch is not completion".into(),
            },
        )
    }

    async fn finished(&self, id: &str) {
        let key = (root(&self.store).unwrap(), id.to_owned());
        tokio::time::timeout(STOP_TIMEOUT + Duration::from_secs(2), async {
            loop {
                if self.store.get_terminal_job(id).unwrap().unwrap().status != "running"
                    && !interactive_jobs().lock().contains_key(&key)
                {
                    break;
                }
                tokio::time::sleep(PTY_IO_TICK).await;
            }
        })
        .await
        .expect("PTY必须有界落终态");
    }
}

impl Drop for GatewayFixture {
    fn drop(&mut self) {
        self.gateway.stop_owned_background();
        crate::round_trace::end(&self.session);
        let root = root(&self.store).unwrap();
        // 失败fixture若尚有原child，保留原输出以便显式清理，不删除活job下的目录。
        let active = interactive_jobs()
            .lock()
            .keys()
            .any(|(other, _)| other == &root);
        if !active {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }
}

#[tokio::test]
async fn shutdown空扫描屏障后迟到pty拒绝_原owner和同根新owner都不可复活() {
    let fixture = GatewayFixture::new();
    let entered = Cell::new(false);
    let result = fixture.gateway.start_interactive_after_check(
        "printf must-not-spawn",
        &fixture.session,
        Some(1),
        fixture.workspace.clone(),
        false,
        || {
            // 精确停在首次check后、registries前；共用shutdown真实关闭/扫描函数，无sleep/调度猜测。
            let (background, interactive) = fixture.gateway.close_background_admission().unwrap();
            assert!(background.is_empty());
            assert!(interactive.is_empty());
            entered.set(true);
        },
    );
    assert!(entered.get());
    assert!(!result.ok);
    assert!(result.error.unwrap().contains("已关闭"));
    assert!(fixture.store.list_terminal_jobs().unwrap().is_empty());
    assert!(!fixture.gateway.background_accepting.load(Ordering::Acquire));
    let next_owner = background_admission(&fixture.store);
    assert!(!next_owner.load(Ordering::Acquire));
    let again = fixture.gateway.start_interactive_at(
        "printf still-must-not-spawn",
        &fixture.session,
        Some(1),
        fixture.workspace.clone(),
        false,
    );
    assert!(!again.ok);
    assert!(fixture.store.list_terminal_jobs().unwrap().is_empty());
}

#[derive(Debug)]
struct NeverReaped;
impl portable_pty::ChildKiller for NeverReaped {
    fn kill(&mut self) -> io::Result<()> {
        panic!("不能调用潜在blocking portable killer")
    }
    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(Self)
    }
}
impl portable_pty::Child for NeverReaped {
    fn try_wait(&mut self) -> io::Result<Option<portable_pty::ExitStatus>> {
        Ok(None)
    }
    fn wait(&mut self) -> io::Result<portable_pty::ExitStatus> {
        panic!("不能调用blocking wait")
    }
    fn process_id(&self) -> Option<u32> {
        None
    }
}

#[tokio::test(start_paused = true)]
async fn 未回收child不detach线程不注销原handle_记录unknown且stop返回错误() {
    let fixture = GatewayFixture::new();
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .unwrap();
    let io = PtyIo::from_master(pair.master.as_ref()).unwrap();
    drop(pair.slave);
    let now = now_ms();
    let record = TerminalJobRecord {
        id: format!("pty-{}", crate::types::new_id()),
        session_id: fixture.session.clone(),
        workspace: fixture.workspace.display().to_string(),
        command: "synthetic-never-reaped".into(),
        started_at_ms: now,
        deadline_at_ms: now + 1000,
        finished_at_ms: None,
        status: "running".into(),
        exit_code: None,
        output_bytes: 0,
        log_bytes: 0,
        output_chunks: 0,
        output_truncated: false,
        output_end_byte: Some(0),
        output_preview: String::new(),
        error: None,
        action_phase: "prepared".into(),
        action_started_at_ms: None,
        action_finished_at_ms: None,
        effect_state: "none".into(),
        receipt_recorded_at_ms: None,
        verification_action: None,
    };
    put_terminal_job(&fixture.store, &record).unwrap();
    let mut record = record;
    mark_action_started(&mut record);
    put_terminal_job(&fixture.store, &record).unwrap();
    let runner = {
        let coordination = evidence_coordination(&root(&fixture.store).unwrap());
        let closed = coordination.lock();
        TerminalRunnerProof::capture_locked(&fixture.store, &record, &closed).unwrap()
    };
    let record = Arc::new(Mutex::new(record));
    let key = (root(&fixture.store).unwrap(), record.lock().id.clone());
    let (stop, _) = watch::channel(false);
    let persist = Arc::new(Mutex::new(true));
    let progress = watch::channel(()).0;
    let control = Arc::new(InteractiveControl {
        master: Mutex::new(pair.master),
        io,
        child: Mutex::new(PtyChild::new(Box::new(NeverReaped))),
        input: Mutex::new(()),
        input_closed: AtomicBool::new(false),
        input_error: Mutex::new(None),
        deadline: std::time::Instant::now() + Duration::from_secs(1),
        cancellation: None,
    });
    let live = LiveInteractiveJob {
        key: key.clone(),
        control: control.clone(),
        stop: stop.clone(),
        worker: Arc::new(tokio::sync::Mutex::new(None)),
        record: record.clone(),
        persist: persist.clone(),
        owner: Arc::downgrade(&fixture.gateway.background_accepting),
        progress: progress.clone(),
    };
    let capture = Arc::new(Capture {
        record,
        output: Arc::new(Mutex::default()),
        progress,
        store: fixture.store.clone(),
        stop,
        limit: 8192,
        persist,
        events: tokio::sync::broadcast::channel(8).0,
        published_at: Mutex::new(None),
        runner: Mutex::new(Some(runner)),
    });
    interactive_jobs().lock().insert(key.clone(), live.clone());
    let authorized = fixture
        .gateway
        .authorized_interactive(&fixture.session, &key.1, true)
        .unwrap();
    assert!(
        interactive_jobs().try_lock().is_some(),
        "授权clone后必须释放全局registry"
    );
    assert!(
        authorized.record.try_lock().is_some(),
        "PTY I/O前必须释放record"
    );
    {
        let _input = authorized.control.input.lock();
        request_interactive_stop(&authorized.control, &authorized.stop);
        assert!(*authorized.stop.borrow());
        assert!(authorized.control.input_closed.load(Ordering::Acquire));
        // 故意持输入锁仍能完成停止请求；不把writer和killer重新并成一把control锁。
    }
    let handle = tokio::spawn(run_interactive_job(
        InteractiveRegistration {
            key: key.clone(),
            reaped: false,
        },
        capture,
        control.clone(),
        tokio::time::Instant::now(),
    ));
    *live.worker.lock().await = Some(handle);
    tokio::time::advance(PTY_REAP_TIMEOUT + PTY_IO_TICK).await;
    assert!(stop_interactive_and_wait(live).await.is_err());
    assert!(interactive_jobs().lock().contains_key(&key));
    assert!(control.child.lock().status.is_none());
    let row = fixture.row(&key.1);
    assert_eq!(row.record.status, "interrupted");
    assert_eq!(row.record.effect_state, "unknown");
    assert!(row.completion.is_none());
    // 仅删除没有OS child的合成测试对象；生产NeverReaped路径不得丢弃原handle。
    interactive_jobs().lock().remove(&key);
}

const PYTHON: &str = "/usr/bin/python3";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "未来授权验收：真实隔离PTY/Python；本批禁止运行"]
async fn real_raw不读stdin_超限不发送_填满后partial失败仍能kill并落unknown() {
    assert!(
        Path::new(PYTHON).is_file(),
        "fixture要求固定本地Python，不能静默跳过"
    );
    let fixture = GatewayFixture::new();
    let ready = fixture.workspace.join("ready");
    let command = "exec /usr/bin/python3 -c 'import time,tty; tty.setraw(0); open(\"ready\",\"w\").close(); time.sleep(30)'";
    let (id, _) = fixture.launch(command, 20).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !ready.exists() {
            tokio::time::sleep(PTY_IO_TICK).await;
        }
    })
    .await
    .unwrap();
    // ready是固定fixture的文件屏障，不是public/模型自报完成证明。
    let oversized = fixture.gateway.write_interactive(
        &fixture.session,
        &id,
        &"x".repeat(PTY_MAX_INPUT_BYTES + 1),
    );
    assert!(!oversized.ok);
    assert!(!*fixture
        .gateway
        .authorized_interactive(&fixture.session, &id, true)
        .unwrap()
        .stop
        .borrow());
    let mut failed = false;
    for _ in 0..16 {
        let result = fixture.gateway.write_interactive(
            &fixture.session,
            &id,
            &"x".repeat(PTY_MAX_INPUT_BYTES),
        );
        if !result.ok {
            assert!(result.error.unwrap().contains("不得自动重发"));
            failed = true;
            break;
        }
    }
    assert!(failed, "raw未读输入必须在固定有界提交总量内触发背压");
    let _ = tokio::time::timeout(
        STOP_TIMEOUT,
        fixture.gateway.kill_interactive(&fixture.session, &id),
    )
    .await
    .unwrap();
    fixture.finished(&id).await;
    let row = fixture.row(&id);
    assert_eq!(row.record.effect_state, "unknown");
    assert!(row.completion.is_none());
    assert!(!interactive_jobs()
        .lock()
        .contains_key(&(root(&fixture.store).unwrap(), id)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "未来授权验收：真实raw满输入与并发kill；原写任务必须join，本批禁止运行"]
async fn real_raw满缓冲write在途不占registry或killer锁_取消后原写任务必须收束() {
    assert!(Path::new(PYTHON).is_file());
    let fixture = GatewayFixture::new();
    let command = "exec /usr/bin/python3 -c 'import time,tty; tty.setraw(0); open(\"ready\",\"w\").close(); time.sleep(30)'";
    let (id, _) = fixture.launch(command, 20).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !fixture.workspace.join("ready").exists() {
            tokio::time::sleep(PTY_IO_TICK).await;
        }
    })
    .await
    .unwrap();
    let live = fixture
        .gateway
        .authorized_interactive(&fixture.session, &id, true)
        .unwrap();
    // 固定隔离child的故障注入：直接填同一非阻塞master，不另起writer线程/队列。
    let mut full = false;
    for _ in 0..256 {
        match live.control.io.write(&[b'x'; 4096]) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                full = true;
                break;
            }
            Err(error) => panic!("fill fixture: {error}"),
        }
    }
    assert!(full);
    let writer_live = live.clone();
    let writer = tokio::spawn(async move {
        writer_live
            .control
            .write(&writer_live.stop, &[b'x'; PTY_MAX_INPUT_BYTES], false)
    });
    tokio::time::timeout(PTY_INPUT_TIMEOUT, async {
        while live.control.input.try_lock().is_some() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("fixture必须观察到原有界输入在途");
    assert!(interactive_jobs().try_lock().is_some());
    let (write, stopped) = tokio::join!(
        writer,
        fixture.gateway.kill_interactive(&fixture.session, &id)
    );
    let error = write.unwrap().err().expect("取消在途输入不能伪成功");
    assert!(error.to_string().contains("不得自动重发"));
    assert!(!stopped.ok);
    fixture.finished(&id).await;
    let row = fixture.row(&id);
    assert_eq!(row.record.effect_state, "unknown");
    assert!(row.completion.is_none());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "未来授权验收：真实setsid escaped slave；本批禁止运行"]
async fn real_escaped_setsid持slave_根零退出也必须有限drain_unknown不签proof() {
    assert!(Path::new(PYTHON).is_file());
    let fixture = GatewayFixture::new();
    // 本地Unix socket只作为fixture Drop guard：宿主关闭连接即释放holder，不保存或重放PID。
    use std::os::unix::net::{UnixListener, UnixStream};
    let listener = UnixListener::bind(fixture.workspace.join("holder.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::fs::write(
        fixture.workspace.join("holder.py"),
        r#"import os, signal, socket
signal.signal(signal.SIGHUP, signal.SIG_IGN)
r, w = os.pipe()
p = os.fork()
if p:
    os.close(w)
    os.read(r, 1)
    os._exit(0)
os.close(r)
os.setsid()
s = socket.socket(socket.AF_UNIX)
s.connect('holder.sock')
os.write(w, b'1')
os.close(w)
s.settimeout(8)
s.recv(1)
"#,
    )
    .unwrap();
    let (id, call) = fixture.launch("exec /usr/bin/python3 holder.py", 10).await;
    let holder: UnixStream = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(PTY_IO_TICK).await
                }
                Err(error) => panic!("holder guard: {error}"),
            }
        }
    })
    .await
    .unwrap();
    fixture.finished(&id).await;
    let row = fixture.row(&id);
    assert_eq!(row.record.status, "interrupted");
    assert_eq!(row.record.effect_state, "unknown");
    assert!(row.record.error.as_deref().unwrap().contains("drain"));
    assert!(row.completion.is_none());
    assert!(!ToolGateway::confirmed_terminal_test_receipt(
        &fixture.store,
        &fixture.session,
        &fixture.workspace,
        &call
    )
    .unwrap());
    assert!(!interactive_jobs()
        .lock()
        .contains_key(&(root(&fixture.store).unwrap(), id)));
    drop(holder);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "未来授权验收：真实本地PTY正常退出、取消及deadline；本批禁止运行"]
async fn real正常有限输出可证明_持有stdin超时与取消只保留真实失败回执() {
    assert!(Path::new(PYTHON).is_file());
    let fixture = GatewayFixture::new();
    let (id, call) = fixture.launch("printf pty-finite-success", 5).await;
    fixture.finished(&id).await;
    assert!(ToolGateway::confirmed_terminal_test_receipt(
        &fixture.store,
        &fixture.session,
        &fixture.workspace,
        &call
    )
    .unwrap());
    let (id, _) = fixture
        .launch("exec /usr/bin/python3 -c 'import time; time.sleep(30)'", 1)
        .await;
    fixture.finished(&id).await;
    assert_eq!(fixture.row(&id).record.status, "timedOut");
    let (id, _) = fixture
        .launch("exec /usr/bin/python3 -c 'import time; time.sleep(30)'", 10)
        .await;
    fixture.gateway.cancel_background_session(&fixture.session);
    fixture.finished(&id).await;
    assert_eq!(fixture.row(&id).record.status, "cancelled");
    fixture.gateway.shutdown_background().await.unwrap();
}
