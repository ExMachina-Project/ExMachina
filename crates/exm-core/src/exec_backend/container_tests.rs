use super::*;
use crate::execution_context::WorkspaceBoundary;
use crate::types::ToolScope;
use serde_json::{json, Value};
use std::collections::VecDeque;

// 非 ignored 用例只用参数、内存响应、故障 future 和隔离目录，不启动容器。
// FixtureVerification 只证明本测试的固定输入，不是 production registration evidence。
struct FixtureVerification { current: AtomicBool }

impl ContainerBackendVerification for FixtureVerification {
    fn check_current(&self, descriptor: &ExecutionBackendDescriptor, runtime: &ContainerRuntimeBinding) -> Result<(), String> {
        if !self.current.load(Ordering::Acquire) || descriptor != &descriptor_for(runtime.config(), BackendReadiness::Ready)? {
            return Err("fixture registration revoked".into());
        }
        Ok(())
    }
}

fn config() -> ContainerRuntimeConfig {
    ContainerRuntimeConfig {
        runtime_path: "/usr/bin/docker".into(), runtime_sha256: "a".repeat(64),
        daemon_socket: "/run/docker.sock".into(), client_config_dir: "/var/lib/exm-fixture/empty-client".into(),
        image: format!("fixture.invalid/approved@sha256:{}", "b".repeat(64)),
        platform: "linux/amd64".into(), uid: 1001, gid: 1001, max_memory_mb: 256,
        max_processes: 16, max_timeout_ms: 60_000, tmpfs_mb: 8,
        control_timeout_ms: 50, host_nonce: "fixture-host-generation".into(),
    }
}

fn prepared() -> PreparedJob {
    let config = config();
    let descriptor = descriptor_for(&config, BackendReadiness::Ready).unwrap();
    let mut execution = ExecutionContext::root(
        "session-container-fixture", WorkspaceBoundary::project("/project-fixture"),
        ToolScope::Tools, ["terminal"], false, false, Some(20),
    ).unwrap();
    execution.root_execution_id = "exec-container-fixture".into();
    execution.execution_id = "exec-container-fixture".into();
    execution.evidence_session_id = "evidence-container-fixture".into();
    execution.budget.root_execution_id = execution.root_execution_id.clone();
    execution.cancellation.token_id = "cancel-container-fixture".into();
    let identity = IdentityRequest { uid: Some(config.uid), gid: Some(config.gid), elevated: false };
    let authority = BackendAuthorization::new(execution.clone(), Some("project-fixture".into()), identity.clone()).unwrap();
    let request = BackendSelectionRequest {
        execution: execution.clone(), project_id: Some("project-fixture".into()), required_tools: tools(&["terminal"]),
        browser: false, network: NetworkRequirement::none(),
        mounts: vec![MountRequest { host_path: "/project-fixture".into(), read_only: false, purpose: "fixture".into() }],
        identity: identity.clone(), resources: ResourceRequest { memory_mb: Some(128), processes: Some(8), timeout_ms: 10_000 },
        persistence: PersistenceCapability::ProjectWorkspace, cancellation: true, external_effects: false,
        isolation_required: true, preferred: Vec::new(), required_backend: Some("container".into()),
    };
    let selection = BackendSelection {
        schema_version: EXEC_BACKEND_SCHEMA_VERSION, backend: descriptor,
        binding: BackendExecutionBinding {
            root_execution_id: execution.root_execution_id.clone(), execution_id: execution.execution_id.clone(),
            session_id: execution.session_id.clone(), project_id: request.project_id.clone(),
        },
        network: request.network.clone(), mounts: request.mounts.clone(), identity,
        resources: request.resources.clone(), browser: false, isolation_required: true, rejected: Vec::new(),
    };
    PreparedJob {
        spec: JobSpec {
            execution, project_id: request.project_id.clone(), backend_id: "container".into(), operation: JobOperation::Write,
            operation_id: "fixture-operation".into(), command: vec!["/usr/bin/printf".into(), "%s".into(), "fixture".into()],
            timeout_ms: 10_000, artifacts: Vec::new(), summary: "fixture only".into(),
        },
        selection, authority, request, source_binding: None, host_binding: None,
    }
}

fn binding() -> ContainerRuntimeBinding {
    let config = config();
    ContainerRuntimeBinding { policy_sha256: policy_digest(&config).unwrap(), config }
}

fn plan() -> LaunchPlan {
    let job = prepared();
    let binding = binding();
    LaunchPlan {
        name: "exm-fixture-unique".into(), labels: scope_labels("fixture-owner", "job-fixture", &job.spec, &binding, None).unwrap(),
        image: binding.config.image.clone(), image_id: Some(format!("sha256:{}", "c".repeat(64))),
        platform: "linux/amd64".into(), user: "1001:1001".into(), memory: 128 * 1024 * 1024, pids: 8,
        tmpfs: "rw,noexec,nosuid,nodev,size=8388608,mode=1777".into(),
        source: "/project-fixture".into(),
        read_only: false, command: bounded_command(&job.spec),
    }
}

fn inspect_value(plan: &LaunchPlan, status: &str) -> Value {
    json!({
        "Id": "d".repeat(64), "Name": format!("/{}", plan.name), "Image": plan.image_id,
        "Config": {
            "Image": plan.image, "User": plan.user, "Labels": plan.labels,
            "Entrypoint": &plan.command[..1], "Cmd": &plan.command[1..], "WorkingDir": "/workspace",
        },
        "HostConfig": {
            "NetworkMode": "none", "Privileged": false, "ReadonlyRootfs": true,
            "CapDrop": ["ALL"], "CapAdd": null, "SecurityOpt": ["no-new-privileges=true"],
            "Memory": plan.memory, "MemorySwap": plan.memory, "PidsLimit": plan.pids,
            "AutoRemove": false, "Binds": null, "Tmpfs": { "/tmp": plan.tmpfs },
            "Devices": [], "DeviceRequests": null, "VolumesFrom": null,
            "Mounts": [{ "Type": "bind", "Source": plan.source, "Target": "/workspace", "ReadOnly": plan.read_only,
                "BindOptions": { "Propagation": "rprivate", "NonRecursive": true } }],
            "PidMode": "", "IpcMode": "none", "UTSMode": "", "CgroupnsMode": "private",
            "PortBindings": {}, "RestartPolicy": { "Name": "no", "MaximumRetryCount": 0 },
            "LogConfig": { "Type": "json-file", "Config": { "max-size": "64k", "max-file": "1" } },
        },
        "Mounts": [{ "Type": "bind", "Source": plan.source, "Destination": "/workspace", "RW": !plan.read_only, "Propagation": "rprivate" }],
        "State": {
            "Status": status, "Running": status == "running", "Paused": false,
            "Restarting": false, "Dead": false, "ExitCode": 0, "Error": "", "OOMKilled": false,
            "StartedAt": if status == "created" { "0001-01-01T00:00:00Z" } else { "2026-12-01T00:00:00Z" },
            "FinishedAt": if status == "exited" { "2026-12-01T00:00:01Z" } else { "0001-01-01T00:00:00Z" },
        },
    })
}

fn inspect_bytes(plan: &LaunchPlan, status: &str) -> Vec<u8> { serde_json::to_vec(&inspect_value(plan, status)).unwrap() }

#[test]
fn inspect_requires_explicit_empty_or_null_devices_and_rejects_any_device_mapping() {
    let plan = plan();
    for devices in [Value::Null, json!([])] {
        let mut value = inspect_value(&plan, "created");
        value["HostConfig"]["Devices"] = devices;
        assert!(parse_inspect(&serde_json::to_vec(&value).unwrap(), &plan, None).is_ok());
    }
    for devices in [json!([{ "PathOnHost": "/dev/null", "PathInContainer": "/dev/null", "CgroupPermissions": "rwm" }]),
        json!({}), json!(false), json!("null")] {
        let mut value = inspect_value(&plan, "created");
        value["HostConfig"]["Devices"] = devices;
        assert!(parse_inspect(&serde_json::to_vec(&value).unwrap(), &plan, None).is_err());
    }
    let mut value = inspect_value(&plan, "created");
    value["HostConfig"].as_object_mut().unwrap().remove("Devices");
    assert!(parse_inspect(&serde_json::to_vec(&value).unwrap(), &plan, None).is_err(),
        "缺失字段不能冒充明确的空设备列表");
    let value = inspect_bytes(&plan, "created");
    let duplicate = String::from_utf8(value).unwrap().replace("\"Devices\":[]", "\"Devices\":null,\"Devices\":[]");
    assert!(parse_inspect(duplicate.as_bytes(), &plan, None).is_err());
}

#[test]
fn omitted_false_mount_readonly_still_requires_the_exact_effective_mount_mode() {
    for read_only in [false, true] {
        let mut plan = plan();
        plan.read_only = read_only;
        let mut value = inspect_value(&plan, "created");
        value["HostConfig"]["Mounts"][0].as_object_mut().unwrap().remove("ReadOnly");
        assert_eq!(parse_inspect(&serde_json::to_vec(&value).unwrap(), &plan, None).is_ok(), !read_only);
        value["Mounts"][0]["RW"] = json!(!value["Mounts"][0]["RW"].as_bool().unwrap());
        assert!(parse_inspect(&serde_json::to_vec(&value).unwrap(), &plan, None).is_err(),
            "配置字段省略不能覆盖实际挂载权限不符");
    }
    let plan = plan();
    let mut value = inspect_value(&plan, "created");
    value["HostConfig"]["Mounts"][0]["ReadOnly"] = Value::Null;
    assert!(parse_inspect(&serde_json::to_vec(&value).unwrap(), &plan, None).is_err());
}

#[test]
fn mount_plan_uses_only_the_approved_canonical_source() {
    let plan = plan();
    let args = plan.create_args();
    assert!(args.iter().any(|arg| arg.contains("src=/project-fixture,")));
    assert!(!args.iter().any(|arg| arg.contains("/proc/")));
    for section in ["HostConfig", "Mounts"] {
        let mut value = inspect_value(&plan, "created");
        if section == "HostConfig" {
            value["HostConfig"]["Mounts"][0]["Source"] = json!("/proc/fixture/fd/3");
        } else {
            value["Mounts"][0]["Source"] = json!("/proc/fixture/fd/3");
        }
        assert!(parse_inspect(&serde_json::to_vec(&value).unwrap(), &plan, None).is_err());
    }
}

#[tokio::test]
async fn canonical_mount_source_keeps_held_identity_and_rejects_replaced_paths() {
    let root = PathBuf::from("/tmp/opencode").join(format!("container-mount-source-{}", new_id()));
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let root = root.canonicalize().unwrap();
    let project = project.canonicalize().unwrap();
    let file = File::open(&project).unwrap();
    let stamp = FileStamp::of(&file.metadata().unwrap());
    let pin = WorkspacePin { path: project.clone(), project: project.clone(),
        directory: PinnedDirectory::Held(file), stamp, read_only: false };
    pin.check().await.unwrap();
    assert_eq!(pin.mount_source(), project.to_str().unwrap());
    assert!(pin.held_path().starts_with("/proc/"));
    std::fs::rename(&project, root.join("held-original")).unwrap();
    std::fs::create_dir(&project).unwrap();
    assert!(pin.check().await.is_err(), "持有旧目录不能为替换后的同名路径补签");
    std::fs::remove_dir(&project).unwrap();
    std::os::unix::fs::symlink(root.join("held-original"), &project).unwrap();
    assert!(pin.check().await.is_err(), "符号链接不能代替批准的规范挂载来源");
    drop(pin);
    std::fs::remove_dir_all(&root).unwrap();
}

struct ScriptedRuntime {
    replies: parking_lot::Mutex<VecDeque<Result<CliReply, String>>>,
    calls: parking_lot::Mutex<Vec<Vec<String>>>,
    hold: bool,
    entered: tokio::sync::Notify,
}

impl ScriptedRuntime {
    fn new(replies: Vec<Result<CliReply, String>>) -> Arc<Self> {
        Arc::new(Self { replies: parking_lot::Mutex::new(replies.into()), calls: parking_lot::Mutex::new(Vec::new()), hold: false, entered: tokio::sync::Notify::new() })
    }
}

#[async_trait::async_trait]
impl FixtureRuntime for ScriptedRuntime {
    async fn call(&self, args: &[String]) -> Result<CliReply, String> {
        self.calls.lock().push(args.to_vec());
        self.entered.notify_one();
        if self.hold { std::future::pending::<()>().await; }
        self.replies.lock().pop_front().unwrap_or_else(|| Err("unexpected fixture call".into()))
    }
}

fn reply(bytes: Vec<u8>) -> Result<CliReply, String> { Ok(CliReply { success: true, stdout: bytes, stderr: Vec::new() }) }

fn fake_record() -> OwnedContainer {
    let plan = plan();
    let job = prepared();
    OwnedContainer {
        job_id: "job-fixture".into(), reference: "opaque-fixture-reference".into(), fingerprint: "fixture-fingerprint".into(), plan,
        workspace: WorkspacePin {
            path: "/project-fixture".into(), project: "/project-fixture".into(), directory: PinnedDirectory::Fixture,
            stamp: FileStamp { dev: 0, ino: 0, mode: 0, uid: 0, gid: 0, len: 0, mtime: (0, 0), ctime: (0, 0) }, read_only: false,
        },
        evidence: binding_evidence(&job.spec), registration_nonce: None, host_binding: None,
        artifact_before: BTreeMap::new(), container_id: Some("d".repeat(64)),
        create_attempted: true, start_attempted: true, handle_delivered: true, removal_attempted: false,
        stopped_code: None, unknown: Arc::new(AtomicBool::new(false)), cancelled: false,
        deadline: Instant::now() + Duration::from_secs(10), inflight: None, outcome: None, watchdog: None,
    }
}

fn fake_launcher(runtime: Arc<dyn FixtureRuntime>) -> (ContainerBackendLauncher, Arc<ContainerRecord>, BackendJobHandle, Arc<FixtureVerification>) {
    let verification = Arc::new(FixtureVerification { current: AtomicBool::new(true) });
    let record = Arc::new(ContainerRecord::new(fake_record()));
    let runtime_binding = binding();
    let launcher = ContainerBackendLauncher { owner: Arc::new(ContainerOwner {
        descriptor: descriptor_for(runtime_binding.config(), BackendReadiness::Ready).unwrap(), binding: runtime_binding,
        verification: verification.clone(), owner_nonce: format!("test-owner-{}", new_id()), driver: RuntimeDriver::Fixture(runtime),
        jobs: parking_lot::Mutex::new(OwnedJobs { jobs: [("job-fixture".into(), record.clone())].into_iter().collect(), operations: BTreeMap::new() }),
        abandoned: AtomicBool::new(false),
    }) };
    let handle = BackendJobHandle { job_id: "job-fixture".into(), backend_id: "container".into(), reference: "opaque-fixture-reference".into() };
    (launcher, record, handle, verification)
}

#[test]
fn descriptor_stays_unverified_and_has_no_browser_or_implicit_tools() {
    let descriptor = ContainerBackendLauncher::unverified_descriptor(&config()).unwrap();
    assert!(!descriptor.ready());
    assert_eq!(descriptor.capabilities.platforms, ["linux".to_string()].into_iter().collect());
    assert_eq!(descriptor.capabilities.tools, tools(&["terminal"]));
    assert_eq!(descriptor.capabilities.browser, BrowserCapability::Unsupported);
    assert_eq!(descriptor.capabilities.network, NetworkRequirement::none());
}

#[test]
fn config_requires_pinned_image_executable_identity_and_finite_bounds() {
    for fault in ["tag", "short-digest", "upper-digest", "relative-runtime", "root-uid", "root-gid", "zero-memory", "zero-pids", "zero-time", "large-tmpfs", "large-control", "socket-uri"] {
        let mut config = config();
        match fault {
            "tag" => config.image = "alpine:latest".into(),
            "short-digest" => config.image = "alpine@sha256:abc".into(),
            "upper-digest" => config.image = format!("alpine@sha256:{}", "A".repeat(64)),
            "relative-runtime" => config.runtime_path = "docker".into(),
            "root-uid" => config.uid = 0,
            "root-gid" => config.gid = 0,
            "zero-memory" => config.max_memory_mb = 0,
            "zero-pids" => config.max_processes = 0,
            "zero-time" => config.max_timeout_ms = 0,
            "large-tmpfs" => config.tmpfs_mb = 65,
            "large-control" => config.control_timeout_ms = CLI_TIMEOUT_MAX_MS + 1,
            _ => config.daemon_socket = "tcp://127.0.0.1:2375".into(),
        }
        assert!(ContainerBackendLauncher::unverified_descriptor(&config).is_err(), "{fault}");
    }
}

#[test]
fn policy_descriptor_changes_with_complete_runtime_image_nonce_and_limits() {
    let original = ContainerBackendLauncher::unverified_descriptor(&config()).unwrap();
    for fault in ["runtime", "runtime-digest", "image", "host", "socket", "client", "uid", "memory", "pids", "deadline", "tmpfs", "control"] {
        let mut config = config();
        match fault {
            "runtime" => config.runtime_path = "/usr/local/bin/docker".into(),
            "runtime-digest" => config.runtime_sha256 = "e".repeat(64),
            "image" => config.image = format!("fixture.invalid/approved@sha256:{}", "e".repeat(64)),
            "host" => config.host_nonce = "different-generation".into(),
            "socket" => config.daemon_socket = "/run/other.sock".into(),
            "client" => config.client_config_dir = "/var/lib/exm-fixture/other-empty".into(),
            "uid" => config.uid = 1002,
            "memory" => config.max_memory_mb = 512,
            "pids" => config.max_processes = 17,
            "deadline" => config.max_timeout_ms = 59_000,
            "tmpfs" => config.tmpfs_mb = 9,
            _ => config.control_timeout_ms = 51,
        }
        assert_ne!(ContainerBackendLauncher::unverified_descriptor(&config).unwrap(), original, "{fault}");
    }
}

#[test]
fn prepared_requires_exact_descriptor_network_identity_mount_and_resources() {
    let descriptor = descriptor_for(&config(), BackendReadiness::Ready).unwrap();
    assert!(validate_prepared(&prepared(), &descriptor, &binding()).is_ok());
    for fault in ["descriptor", "network", "gid-root", "uid-absent", "memory-absent", "pids-absent", "mount-absent", "mount-extra", "outside", "socket", "read-rw", "budget", "cancelled", "terminal", "relative-program", "timeout"] {
        let mut job = prepared();
        match fault {
            "descriptor" => job.selection.backend.display_name.push('x'),
            "network" => { job.selection.network = NetworkRequirement::loopback(); job.request.network = job.selection.network.clone(); },
            "gid-root" => { job.selection.identity.gid = Some(0); job.request.identity = job.selection.identity.clone(); job.authority.identity = job.selection.identity.clone(); },
            "uid-absent" => { job.selection.identity = IdentityRequest::default(); job.request.identity = job.selection.identity.clone(); job.authority.identity = job.selection.identity.clone(); },
            "memory-absent" => { job.selection.resources.memory_mb = None; job.request.resources.memory_mb = None; },
            "pids-absent" => { job.selection.resources.processes = None; job.request.resources.processes = None; },
            "mount-absent" => { job.selection.mounts.clear(); job.request.mounts.clear(); },
            "mount-extra" => { job.selection.mounts.push(job.selection.mounts[0].clone()); job.request.mounts = job.selection.mounts.clone(); },
            "outside" => { job.selection.mounts[0].host_path = "/outside".into(); job.request.mounts = job.selection.mounts.clone(); },
            "socket" => { job.selection.mounts[0].host_path = "/project-fixture/docker.sock".into(); job.request.mounts = job.selection.mounts.clone(); },
            "read-rw" => job.spec.operation = JobOperation::Read,
            "budget" => job.spec.execution.budget.max_steps = 0,
            "cancelled" => job.spec.execution.cancellation.explicitly_cancelled = true,
            "terminal" => job.request.required_tools.clear(),
            "relative-program" => job.spec.command[0] = "sh".into(),
            _ => job.spec.timeout_ms = 60_001,
        }
        assert!(validate_prepared(&job, &descriptor, &binding()).is_err(), "{fault}");
    }
}

#[test]
fn readonly_selection_is_not_rewritten_into_writable_workspace() {
    let mut job = prepared();
    job.spec.operation = JobOperation::Read;
    job.request.mounts[0].read_only = true;
    job.selection.mounts = job.request.mounts.clone();
    assert!(validate_prepared(&job, &job.selection.backend, &binding()).is_ok());
    let mut plan = plan();
    plan.read_only = true;
    assert!(plan.create_args().iter().any(|arg| arg.contains("dst=/workspace,readonly,")));
}

#[test]
fn argv_is_fixed_no_pull_no_shell_no_credentials_and_has_hard_limits() {
    let plan = plan();
    let args = plan.create_args();
    for required in ["--pull=never", "--network=none", "--read-only", "--cap-drop=ALL", "--security-opt=no-new-privileges=true", "--memory", "--memory-swap", "--pids-limit", "--ipc=none", "--cgroupns=private"] {
        assert!(args.iter().any(|arg| arg == required), "{required}");
    }
    for forbidden in ["--privileged", "--env-file", "--volume", "--volumes-from", "--device", "--publish", "--pid=host", "--network=host", "--rm"] {
        assert!(!args.iter().any(|arg| arg == forbidden), "{forbidden}");
    }
    assert_eq!(args.iter().filter(|arg| arg.as_str() == "--mount").count(), 1);
    assert_eq!(args.iter().filter(|arg| arg.starts_with("--env")).count(), 1);
    assert!(args.contains(&DEADLINE_PROGRAM.to_string()));
    assert_eq!(plan.command.iter().take(5).map(String::as_str).collect::<Vec<_>>(),
        vec![DEADLINE_PROGRAM, "--signal=KILL", "--kill-after=1s", "--", "10.000s"]);
    assert!(!args.iter().any(|arg| arg == "sh" || arg == "-c"));
}

#[test]
fn user_argv_metacharacters_stay_after_fixed_image_boundary() {
    let mut plan = plan();
    plan.command.push("$(touch /host); --privileged --network=host".into());
    let args = plan.create_args();
    let image = args.iter().position(|arg| arg == &plan.image).unwrap();
    assert_eq!(args[image - 1], "--");
    assert_eq!(args.last().unwrap(), "$(touch /host); --privileged --network=host");
    assert!(!args[..image].iter().any(|arg| arg.contains("touch /host")));
}

#[test]
fn image_inspect_rejects_implicit_volumes_foreign_digest_and_platform() {
    let plan = plan();
    let image = json!({ "Id": plan.image_id, "RepoDigests": [plan.image], "Os": "linux", "Architecture": "amd64", "Config": { "Volumes": null } });
    assert!(parse_image(&serde_json::to_vec(&image).unwrap(), &plan).is_ok());
    for fault in ["volumes", "digest", "platform", "id"] {
        let mut changed = image.clone();
        match fault {
            "volumes" => changed["Config"]["Volumes"] = json!({ "/host": {} }),
            "digest" => changed["RepoDigests"] = json!(["other@sha256:wrong"]),
            "platform" => changed["Architecture"] = json!("arm64"),
            _ => changed["Id"] = json!("short"),
        }
        assert!(parse_image(&serde_json::to_vec(&changed).unwrap(), &plan).is_err(), "{fault}");
    }
}

#[test]
fn runtime_id_parser_rejects_short_ids_multiple_ids_and_ready_text() {
    assert_eq!(parse_id(format!("{}\n", "d".repeat(64)).as_bytes()).unwrap(), "d".repeat(64));
    for raw in ["Ready".to_string(), "d".repeat(12), format!("{}\n{}", "d".repeat(64), "e".repeat(64)), format!(" {}", "d".repeat(64)), format!("{}\r\n", "d".repeat(64))] {
        assert!(parse_id(raw.as_bytes()).is_err());
    }
}

#[test]
fn inspect_requires_exact_full_id_and_every_owner_scope_label() {
    let plan = plan();
    let good = inspect_bytes(&plan, "exited");
    assert!(matches!(parse_inspect(&good, &plan, Some(&"d".repeat(64))).unwrap().1, Observation::Stopped(0)));
    assert!(parse_inspect(&good, &plan, Some(&"e".repeat(64))).is_err());
    for key in plan.labels.keys() {
        let mut changed = inspect_value(&plan, "exited");
        changed["Config"]["Labels"].as_object_mut().unwrap().remove(key);
        assert!(parse_inspect(&serde_json::to_vec(&changed).unwrap(), &plan, None).is_err(), "{key}");
    }
    let mut changed = inspect_value(&plan, "exited");
    changed["Config"]["Labels"][format!("{LABEL_PREFIX}foreign")] = json!("other-owner");
    assert!(parse_inspect(&serde_json::to_vec(&changed).unwrap(), &plan, None).is_err());
}

#[test]
fn inspect_rejects_identity_network_mount_and_resource_drift() {
    let plan = plan();
    for (pointer, value) in [
        ("/Config/User", json!("0:0")), ("/Config/Image", json!("alpine:latest")),
        ("/HostConfig/NetworkMode", json!("host")), ("/HostConfig/Privileged", json!(true)),
        ("/HostConfig/ReadonlyRootfs", json!(false)), ("/HostConfig/Memory", json!(0)),
        ("/HostConfig/PidsLimit", json!(-1)), ("/HostConfig/CapAdd", json!(["SYS_ADMIN"])),
        ("/HostConfig/SecurityOpt", json!([])), ("/HostConfig/PidMode", json!("host")),
        ("/HostConfig/IpcMode", json!("host")), ("/HostConfig/AutoRemove", json!(true)),
        ("/HostConfig/Mounts/0/BindOptions/NonRecursive", json!(false)),
        ("/Mounts/0/Source", json!("/")), ("/Mounts/0/RW", json!(false)),
    ] {
        let mut value_before = inspect_value(&plan, "exited");
        *value_before.pointer_mut(pointer).unwrap() = value;
        assert!(parse_inspect(&serde_json::to_vec(&value_before).unwrap(), &plan, None).is_err(), "{pointer}");
    }
}

#[test]
fn inspect_never_treats_created_default_zero_or_running_false_alone_as_success() {
    let plan = plan();
    assert_eq!(parse_inspect(&inspect_bytes(&plan, "created"), &plan, None).unwrap().1, Observation::Created);
    for fault in ["zero-time", "running", "dead", "paused", "error", "oom-zero", "bad-json"] {
        let mut value = inspect_value(&plan, "exited");
        match fault {
            "zero-time" => value["State"]["StartedAt"] = json!("0001-01-01T00:00:00Z"),
            "running" => value["State"]["Running"] = json!(true),
            "dead" => value["State"]["Dead"] = json!(true),
            "paused" => value["State"]["Paused"] = json!(true),
            "error" => value["State"]["Error"] = json!("runtime failure"),
            "oom-zero" => value["State"]["OOMKilled"] = json!(true),
            _ => { value.as_object_mut().unwrap().remove("State"); },
        }
        assert!(parse_inspect(&serde_json::to_vec(&value).unwrap(), &plan, None).is_err(), "{fault}");
    }
}

#[test]
fn duplicate_owner_labels_are_protocol_failure_not_last_value_wins() {
    let plan = plan();
    let value = serde_json::to_string(&inspect_value(&plan, "exited")).unwrap();
    let key = format!("{LABEL_PREFIX}owner");
    let needle = format!("\"{key}\":\"fixture-owner\"");
    let repeated = value.replacen(&needle, &format!("\"{key}\":\"foreign\",{needle}"), 1);
    assert_ne!(value, repeated);
    assert!(parse_inspect(repeated.as_bytes(), &plan, None).is_err());
}

#[test]
fn artifact_paths_are_explicit_workspace_files_not_root_or_traversal_aliases() {
    let record = fake_record();
    assert!(artifact_relative(&record.workspace, "/project-fixture/result.txt").is_ok());
    for path in ["/project-fixture", "/project-fixture/../secret", "/outside/result.txt", "result.txt", "/project-fixture/docker.sock/../file"] {
        assert!(artifact_relative(&record.workspace, path).is_err(), "{path}");
    }
}

#[test]
fn labels_cover_root_child_evidence_project_operation_without_raw_private_ids() {
    let job = prepared();
    let labels = scope_labels("owner-a", "job-fixture", &job.spec, &binding(), None).unwrap();
    assert_eq!(labels.len(), 15);
    for key in ["root", "execution", "parent", "session", "evidence", "project", "workspace", "operation", "scope"] {
        assert!(lowercase_digest(&labels[&format!("{LABEL_PREFIX}{key}")]));
    }
    assert!(!labels.values().any(|value| value == &job.spec.execution.session_id));
    let changed = scope_labels("owner-b", "job-fixture", &job.spec, &binding(), None).unwrap();
    assert_ne!(changed, labels);
}

#[test]
fn typed_digest_groups_keep_complete_identity_through_shared_log_redaction() {
    let original = "d".repeat(64);
    let metadata = json!({ "containerIdHexGroups": hex_groups(&original), "sha256HexGroups": hex_groups(&original) });
    let safe = crate::tools::redact_str(&serde_json::to_string(&metadata).unwrap());
    let decoded: Value = serde_json::from_str(&safe).unwrap();
    let joined = decoded["containerIdHexGroups"].as_array().unwrap().iter().map(|value| value.as_str().unwrap()).collect::<String>();
    assert_eq!(joined, original);
}

#[test]
fn logs_are_redacted_utf8_bounded_and_not_success_protocol() {
    let mut logs = Vec::new();
    append_log(&mut logs, "", "Authorization: Bearer fixture-private-secret");
    append_log(&mut logs, "", &"中".repeat(MAX_JOB_LOG_BYTES));
    for _ in 0..300 { append_log(&mut logs, "", "more"); }
    assert!(logs.len() <= MAX_JOB_LOGS);
    assert!(logs.iter().map(String::len).sum::<usize>() <= MAX_JOB_LOG_BYTES);
    assert!(!logs.iter().any(|log| log.contains("fixture-private-secret")));
    assert!(parse_id(b"container complete exitCode=0 Ready").is_err());
}

#[tokio::test]
async fn foreign_owner_never_receives_kill_or_rm_and_original_handle_is_retained() {
    let mut foreign = inspect_value(&plan(), "running");
    foreign["Config"]["Labels"][format!("{LABEL_PREFIX}owner")] = json!("foreign");
    let runtime = ScriptedRuntime::new(vec![reply(serde_json::to_vec(&foreign).unwrap())]);
    let (launcher, record, handle, _) = fake_launcher(runtime.clone());
    assert!(launcher.cancel(&handle).await.is_err());
    assert!(record.lock().await.unknown());
    assert!(launcher.owner.jobs.lock().jobs.contains_key(&handle.job_id));
    assert_eq!(runtime.calls.lock().len(), 1);
    assert!(!runtime.calls.lock().iter().any(|args| matches!(args[0].as_str(), "kill" | "rm")));
}

#[tokio::test]
async fn accepted_kill_without_confirmed_stop_is_unknown_not_cancelled() {
    let runtime = ScriptedRuntime::new(vec![reply(inspect_bytes(&plan(), "running")), reply(format!("{}\n", "d".repeat(64)).into_bytes()), reply(inspect_bytes(&plan(), "running"))]);
    let (launcher, record, handle, _) = fake_launcher(runtime.clone());
    assert!(launcher.cancel(&handle).await.is_err());
    assert!(record.lock().await.unknown());
    assert_eq!(runtime.calls.lock().iter().filter(|args| args[0] == "kill").count(), 1);
    assert!(!runtime.calls.lock().iter().any(|args| args[0] == "rm"));
}

#[tokio::test]
async fn cancel_confirms_same_id_labels_and_stopped_exit_before_ack() {
    let runtime = ScriptedRuntime::new(vec![reply(inspect_bytes(&plan(), "running")), reply(format!("{}\n", "d".repeat(64)).into_bytes()), reply(inspect_bytes(&plan(), "exited"))]);
    let (launcher, record, handle, _) = fake_launcher(runtime);
    assert!(launcher.cancel(&handle).await.is_ok());
    assert!(record.lock().await.cancelled);
    assert_eq!(record.lock().await.stopped_code, Some(0));
}

#[tokio::test]
async fn unknown_reap_may_release_exact_container_but_never_resign_success_or_artifacts() {
    let runtime = ScriptedRuntime::new(vec![reply(inspect_bytes(&plan(), "exited")), reply(inspect_bytes(&plan(), "exited")), reply(format!("{}\n", "d".repeat(64)).into_bytes())]);
    let (launcher, record, handle, _) = fake_launcher(runtime.clone());
    record.unknown.store(true, Ordering::Release);
    let outcome = launcher.reap(&handle).await.unwrap();
    assert_eq!(outcome.code, None);
    assert!(outcome.artifacts.is_empty() && outcome.logs.is_empty());
    assert!(record.lock().await.outcome.is_some());
    assert!(launcher.owner.jobs.lock().jobs.contains_key(&handle.job_id));
    assert_eq!(runtime.calls.lock().iter().filter(|args| args[0] == "rm").count(), 1);
}

#[tokio::test]
async fn failed_rm_retains_handle_and_is_not_retried_automatically() {
    let runtime = ScriptedRuntime::new(vec![reply(inspect_bytes(&plan(), "exited")), reply(inspect_bytes(&plan(), "exited")), Err("rm transport lost".into()), reply(inspect_bytes(&plan(), "exited"))]);
    let (launcher, record, handle, _) = fake_launcher(runtime.clone());
    record.unknown.store(true, Ordering::Release);
    assert!(launcher.reap(&handle).await.is_err());
    assert!(launcher.reap(&handle).await.is_err());
    assert!(record.lock().await.outcome.is_none());
    assert_eq!(runtime.calls.lock().iter().filter(|args| args[0] == "rm").count(), 1);
}

#[tokio::test]
async fn wrong_opaque_handle_and_wrong_backend_never_control_delivered_container() {
    let runtime = ScriptedRuntime::new(Vec::new());
    let (launcher, record, mut handle, _) = fake_launcher(runtime.clone());
    handle.reference = "wrong-reference".into();
    assert!(launcher.cancel(&handle).await.is_err());
    handle.reference = handle.job_id.clone();
    handle.backend_id = "other-backend".into();
    assert!(launcher.reap(&handle).await.is_err());
    assert!(runtime.calls.lock().is_empty());
    assert!(record.lock().await.outcome.is_none());
}

#[tokio::test]
async fn revoked_verification_blocks_runtime_and_retains_owner() {
    let runtime = ScriptedRuntime::new(Vec::new());
    let (launcher, record, handle, verification) = fake_launcher(runtime.clone());
    verification.current.store(false, Ordering::Release);
    assert!(matches!(launcher.poll(&handle).await, BackendJobPoll::Disconnected { .. }));
    assert!(record.lock().await.unknown());
    assert!(runtime.calls.lock().is_empty());
    assert!(launcher.owner.jobs.lock().jobs.contains_key(&handle.job_id));
}

#[tokio::test]
async fn revoked_execution_lease_preserves_original_cleanup_not_success_delivery() {
    let runtime = ScriptedRuntime::new(vec![reply(inspect_bytes(&plan(), "running")), reply(format!("{}\n", "d".repeat(64)).into_bytes()),
        reply(inspect_bytes(&plan(), "exited")), reply(inspect_bytes(&plan(), "exited")),
        reply(inspect_bytes(&plan(), "exited")), reply(format!("{}\n", "d".repeat(64)).into_bytes())]);
    let (launcher, record, handle, verification) = fake_launcher(runtime.clone());
    verification.current.store(false, Ordering::Release);
    assert!(matches!(launcher.poll(&handle).await, BackendJobPoll::Disconnected { .. }));
    assert!(launcher.cancel(&handle).await.is_ok());
    let outcome = launcher.reap(&handle).await.unwrap();
    assert_eq!(outcome.code, None); assert!(outcome.artifacts.is_empty() && outcome.logs.is_empty());
    assert!(record.reaped.load(Ordering::Acquire)); assert!(record.lock().await.unknown());
    assert_eq!(runtime.calls.lock().iter().filter(|args| args[0] == "kill").count(), 1);
    assert_eq!(runtime.calls.lock().iter().filter(|args| args[0] == "rm").count(), 1);
    assert!(!runtime.calls.lock().iter().any(|args| matches!(args[0].as_str(), "create" | "start" | "logs")));
}

#[tokio::test]
async fn revoked_execution_lease_does_not_allow_cleanup_of_a_foreign_container() {
    let mut foreign = inspect_value(&plan(), "running");
    foreign["Config"]["Labels"][format!("{LABEL_PREFIX}owner")] = json!("foreign-owner");
    let runtime = ScriptedRuntime::new(vec![reply(serde_json::to_vec(&foreign).unwrap())]);
    let (launcher, record, handle, verification) = fake_launcher(runtime.clone());
    verification.current.store(false, Ordering::Release);
    assert!(launcher.cancel(&handle).await.is_err());
    assert!(record.lock().await.unknown()); assert!(!record.reaped.load(Ordering::Acquire));
    assert!(!runtime.calls.lock().iter().any(|args| matches!(args[0].as_str(), "kill" | "rm")));
}

#[tokio::test]
async fn original_registration_weak_borrow_does_not_leak_reaped_holder_or_stop_old_cleanup() {
    struct FixtureHostVerifier {
        launcher: std::sync::Weak<dyn BackendLauncher>, descriptor: ExecutionBackendDescriptor, root: PathBuf,
    }
    impl HostBackendVerifier for FixtureHostVerifier {
        fn verify(&self, claim: &HostBackendClaim) -> Result<(), String> {
            let launcher = self.launcher.upgrade().ok_or("fixture launcher released")?;
            if !Arc::ptr_eq(claim.launcher(), &launcher) || claim.descriptor() != &self.descriptor
                || claim.store_root() != self.root.as_path() || claim.host_nonce().is_empty() || claim.registration_nonce().is_empty()
                || claim.evidence_ref() != "fixture:weak-holder" || claim.expires_at_ms() <= claim.issued_at_ms() {
                return Err("independent isolated holder fixture facts mismatch".into());
            }
            Ok(())
        }
    }
    let root = PathBuf::from("/tmp/opencode").join(format!("container-binding-cycle-{}", new_id()));
    std::fs::create_dir_all(root.join("project")).unwrap();
    let mut cfg = crate::config::ExmConfig::load(&root);
    cfg.use_mock = true; cfg.memory_enabled = false; cfg.mcp_servers.clear(); cfg.nexus.links.clear(); cfg.nexus.devices.clear();
    cfg.llm_profiles.clear(); cfg.active_profile.clear(); cfg.llm.api_key.clear(); cfg.llm.api_keys.clear(); cfg.llm.base_url.clear();
    cfg.data_dir = root.join("data"); cfg.agents_dir = root.join("registry");
    cfg.workspace_root = root.join("project"); cfg.memory_md_path = root.join("project/MEMORY.md");
    let core = Arc::new(crate::Core::with_config(cfg).unwrap());
    let runtime = ScriptedRuntime::new(vec![reply(inspect_bytes(&plan(), "exited")), reply(inspect_bytes(&plan(), "exited")),
        reply(format!("{}\n", "d".repeat(64)).into_bytes())]);
    let (raw, record, handle, _) = fake_launcher(runtime.clone()); let launcher = Arc::new(raw);
    let weak_owner = Arc::downgrade(&launcher.owner); let erased: Arc<dyn BackendLauncher> = launcher.clone();
    let verifier = Arc::new(FixtureHostVerifier { launcher: Arc::downgrade(&erased), descriptor: launcher.descriptor().clone(),
        root: PathBuf::from(core.store.root()).canonicalize().unwrap() });
    let lease = core.register_execution_backend(launcher.descriptor().clone(), erased.clone(), verifier,
        "fixture:weak-holder", Duration::from_secs(60)).unwrap();
    let binding = core.execution_backends().bindings.get("container").unwrap().clone();
    let weak_binding = Arc::downgrade(&binding);
    record.lock().await.host_binding = Some(weak_binding.clone());
    assert!(launcher.owner.execution_current(&*record.lock().await).is_ok());
    drop(binding); drop(lease); drop(core);
    assert!(weak_binding.upgrade().is_none(), "The record must not retain its original registration, which itself owns the launcher");
    assert!(matches!(launcher.poll(&handle).await, BackendJobPoll::Disconnected { .. }));
    assert_eq!(launcher.reap(&handle).await.unwrap().code, None);
    assert!(record.reaped.load(Ordering::Acquire)); assert!(record.lock().await.unknown());
    assert_eq!(runtime.calls.lock().iter().filter(|args| args[0] == "rm").count(), 1);
    drop(erased); drop(launcher); drop(record);
    assert!(weak_owner.upgrade().is_none(), "Reaped holder/runtime pins are not kept alive by a registration ownership cycle");
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn repeated_reap_does_not_release_the_same_holders_new_job_workspace_claim() {
    let runtime = ScriptedRuntime::new(vec![reply(inspect_bytes(&plan(), "exited")), reply(inspect_bytes(&plan(), "exited")),
        reply(format!("{}\n", "d".repeat(64)).into_bytes())]);
    let (launcher, record, handle, _) = fake_launcher(runtime.clone());
    let identity = (932_017, 884_203);
    { let mut entry = record.lock().await; entry.workspace.stamp.dev = identity.0; entry.workspace.stamp.ino = identity.1; entry.mark_unknown(); }
    workspace_claims().lock().insert(identity, WorkspaceClaim { owner: launcher.owner.owner_nonce.clone(), job: handle.job_id.clone(), path: "/project-fixture".into() });
    launcher.reap(&handle).await.unwrap();
    assert!(!workspace_claims().lock().contains_key(&identity));
    // 与生产准入使用同一完整job字段：同holder的后续B已独占该目录。
    workspace_claims().lock().insert(identity, WorkspaceClaim { owner: launcher.owner.owner_nonce.clone(), job: "job-new-b".into(), path: "/project-fixture".into() });
    launcher.reap(&handle).await.unwrap();
    assert_eq!(workspace_claims().lock().get(&identity).unwrap().job, "job-new-b");
    assert_eq!(runtime.calls.lock().iter().filter(|args| args[0] == "rm").count(), 1);
    workspace_claims().lock().remove(&identity);
}

#[tokio::test]
async fn revocation_during_final_rm_preserves_reaped_fact_but_cannot_publish_new_success() {
    struct RevokeAtRm { runtime: Arc<ScriptedRuntime>, verification: parking_lot::Mutex<Option<std::sync::Weak<FixtureVerification>>> }
    #[async_trait::async_trait]
    impl FixtureRuntime for RevokeAtRm {
        async fn call(&self, args: &[String]) -> Result<CliReply, String> {
            if args.first().is_some_and(|arg| arg == "rm") {
                self.verification.lock().as_ref().unwrap().upgrade().unwrap().current.store(false, Ordering::Release);
                tokio::task::yield_now().await;
            }
            self.runtime.call(args).await
        }
    }
    let runtime = ScriptedRuntime::new(vec![reply(inspect_bytes(&plan(), "exited")), reply(b"bounded fixture log".to_vec()),
        reply(inspect_bytes(&plan(), "exited")), reply(format!("{}\n", "d".repeat(64)).into_bytes())]);
    let driver = Arc::new(RevokeAtRm { runtime: runtime.clone(), verification: Default::default() });
    let (launcher, record, handle, verification) = fake_launcher(driver.clone());
    *driver.verification.lock() = Some(Arc::downgrade(&verification));
    let root = PathBuf::from("/tmp/opencode").join(format!("container-final-rm-{}", new_id()));
    std::fs::create_dir(&root).unwrap(); let root = root.canonicalize().unwrap();
    let file = File::open(&root).unwrap(); let stamp = FileStamp::of(&file.metadata().unwrap());
    { let mut entry = record.lock().await; entry.workspace = WorkspacePin { path: root.clone(), project: root.clone(),
        directory: PinnedDirectory::Held(file), stamp, read_only: false }; }
    let outcome = launcher.reap(&handle).await.unwrap();
    assert!(record.reaped.load(Ordering::Acquire)); assert!(record.lock().await.unknown());
    assert_eq!(outcome.code, None); assert!(outcome.artifacts.is_empty() && outcome.logs.is_empty());
    assert_eq!(launcher.reap(&handle).await.unwrap().code, None);
    assert_eq!(runtime.calls.lock().iter().filter(|args| args[0] == "rm").count(), 1);
    std::fs::remove_dir(&root).unwrap();
}

#[tokio::test]
async fn trusted_constructor_rejects_missing_current_verification_before_any_path_probe() {
    let verification = Arc::new(FixtureVerification { current: AtomicBool::new(false) });
    let result = ContainerBackendLauncher::verified(config(), verification).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn partial_start_recovery_key_does_not_become_a_query_or_transferable_handle() {
    let runtime = ScriptedRuntime::new(vec![reply(inspect_bytes(&plan(), "exited"))]);
    let (launcher, record, mut handle, _) = fake_launcher(runtime.clone());
    {
        let mut entry = record.lock().await;
        entry.handle_delivered = false;
        entry.mark_unknown();
    }
    handle.reference = handle.job_id.clone();
    assert!(matches!(launcher.poll(&handle).await, BackendJobPoll::Disconnected { .. }));
    assert!(runtime.calls.lock().is_empty());
    assert!(launcher.cancel(&handle).await.is_ok());
    assert_eq!(runtime.calls.lock().len(), 1);
}

#[tokio::test]
async fn dropped_control_future_is_sticky_unknown_and_later_zero_exit_cannot_clear_it() {
    let runtime = Arc::new(ScriptedRuntime {
        replies: parking_lot::Mutex::new(VecDeque::new()), calls: parking_lot::Mutex::new(Vec::new()),
        hold: true, entered: tokio::sync::Notify::new(),
    });
    let (launcher, record, handle, _) = fake_launcher(runtime.clone());
    let mut poll = Box::pin(launcher.poll(&handle));
    tokio::select! {
        _ = runtime.entered.notified() => {},
        _ = &mut poll => panic!("fixture must remain in flight"),
    }
    drop(poll);
    assert!(record.lock().await.unknown());
    assert!(matches!(launcher.poll(&handle).await, BackendJobPoll::Disconnected { .. }));
    assert_eq!(runtime.calls.lock().len(), 1);
}

#[tokio::test]
async fn oversized_runtime_response_is_unknown_and_does_not_expose_raw_secrets() {
    let runtime = ScriptedRuntime::new(vec![Ok(CliReply { success: true, stdout: vec![b'x'; CLI_OUTPUT_LIMIT + 1], stderr: b"private-token".to_vec() })]);
    let (launcher, record, handle, _) = fake_launcher(runtime);
    let BackendJobPoll::Disconnected { detail } = launcher.poll(&handle).await else { panic!("oversized response cannot succeed") };
    assert!(!detail.contains("private-token"));
    assert!(record.lock().await.unknown());
}

#[tokio::test]
async fn start_error_does_not_count_as_zero_side_effects_or_trigger_second_create() {
    let runtime = ScriptedRuntime::new(vec![Err("create connection lost".into())]);
    let (launcher, record, _, _) = fake_launcher(runtime.clone());
    let mut entry = record.lock().await;
    entry.create_attempted = true;
    let args = entry.plan.create_args();
    assert!(launcher.owner.call(&mut entry, args, CLI_OUTPUT_LIMIT).await.is_err());
    assert!(entry.unknown());
    assert!(entry.create_attempted && entry.outcome.is_none());
    assert_eq!(runtime.calls.lock().len(), 1);
}

#[tokio::test]
async fn running_reap_and_wrong_full_container_id_never_remove_any_container() {
    for status in ["running", "exited"] {
        let mut value = inspect_value(&plan(), status);
        if status == "exited" { value["Id"] = json!("e".repeat(64)); }
        let runtime = ScriptedRuntime::new(vec![reply(serde_json::to_vec(&value).unwrap())]);
        let (launcher, record, handle, _) = fake_launcher(runtime.clone());
        assert!(launcher.reap(&handle).await.is_err());
        assert!(record.lock().await.unknown());
        assert!(!runtime.calls.lock().iter().any(|args| args[0] == "rm"));
    }
}

#[tokio::test]
async fn launcher_drop_only_marks_unknown_and_keeps_original_holder_without_cleanup_call() {
    let runtime = ScriptedRuntime::new(Vec::new());
    let (launcher, record, _, _) = fake_launcher(runtime.clone());
    let original = launcher.owner.clone();
    drop(launcher);
    assert!(original.abandoned.load(Ordering::Acquire));
    assert!(record.unknown.load(Ordering::Acquire));
    assert!(original.jobs.lock().jobs.contains_key("job-fixture"));
    assert!(runtime.calls.lock().is_empty());
}

// 真容器夹具只在维护者预先批准本地镜像及绝对 runtime 后显式 --ignored 执行。
// 不包含 docker pull/build、PATH 探测、生产 Core 自认证工厂或默认可用镜像。
struct ApprovedFixture {
    root: PathBuf,
    job: PreparedJob,
    launcher: ContainerBackendLauncher,
}

impl ApprovedFixture {
    async fn start(&self, job_id: &str) -> BackendJobHandle {
        match self.launcher.start(&self.job, job_id).await {
            Ok(handle) => handle,
            Err(error) => {
                // 仅诊断本夹具原始作业。不会重试 create/start，也不清除 unknown。
                let original = self.launcher.owner.jobs.lock().jobs.get(job_id).cloned();
                if let Some(record) = original {
                    let mut entry = record.lock().await;
                    if entry.create_attempted {
                        let target = entry.container_id.clone().unwrap_or_else(|| entry.plan.name.clone());
                        let diagnostic = self.launcher.owner.call(&mut entry, vec![
                            "container".into(), "inspect".into(), "--format".into(),
                            INSPECT_FORMAT.into(), "--".into(), target,
                        ], CLI_OUTPUT_LIMIT).await;
                        if let Ok(reply) = diagnostic {
                            // 显式批准的隔离夹具只含合成命令、空配置和非凭据 canary。
                            tokio::fs::write(self.root.join("container-inspect.json"), &reply.stdout).await.unwrap();
                            if let Err(parse_error) = serde_json::from_slice::<ContainerInspect>(&reply.stdout) {
                                tokio::fs::write(self.root.join("container-inspect-schema-error.txt"), parse_error.to_string()).await.unwrap();
                            }
                        }
                    }
                }
                panic!("unknown; retain original fixture/owner at {}: {error}", self.root.display());
            }
        }
    }
}

async fn approved_fixture(command: Vec<String>, artifacts: Vec<String>) -> ApprovedFixture {
    let read = |key: &str| std::env::var(key).unwrap_or_else(|_| panic!("ignored fixture requires explicit pre-approved {key}"));
    assert_eq!(read("EXM_CONTAINER_FIXTURE_APPROVED"), "local-isolated-image-only");
    let base = PathBuf::from("/tmp/opencode").join(format!("container-fixture-{}", new_id()));
    let root = base.join("workspace");
    let client = base.join("client");
    tokio::fs::create_dir_all(&root).await.unwrap();
    tokio::fs::create_dir(&client).await.unwrap();
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o700)).await.unwrap();
    tokio::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).await.unwrap();
    let mut config = config();
    config.runtime_path = read("EXM_CONTAINER_FIXTURE_RUNTIME").into();
    config.runtime_sha256 = read("EXM_CONTAINER_FIXTURE_RUNTIME_SHA256");
    config.daemon_socket = read("EXM_CONTAINER_FIXTURE_SOCKET").into();
    config.image = read("EXM_CONTAINER_FIXTURE_IMAGE");
    config.client_config_dir = client;
    config.host_nonce = format!("fixture-host-{}", new_id());
    config.platform = match std::env::consts::ARCH { "aarch64" => "linux/arm64", _ => "linux/amd64" }.into();
    config.control_timeout_ms = CLI_TIMEOUT_MAX_MS;
    config.max_timeout_ms = 60_000;
    let verification = Arc::new(FixtureVerification { current: AtomicBool::new(true) });
    let launcher = ContainerBackendLauncher::verified(config, verification).await.unwrap();
    let mut job = prepared();
    job.spec.execution.workspace = WorkspaceBoundary::project(root.to_str().unwrap());
    job.spec.command = command;
    job.spec.timeout_ms = 30_000;
    job.spec.artifacts = artifacts.into_iter().map(|name| root.join(name).to_str().unwrap().to_string()).collect();
    job.request.execution = job.spec.execution.clone();
    job.request.resources.timeout_ms = job.spec.timeout_ms;
    job.request.mounts[0].host_path = root.to_str().unwrap().into();
    job.authority.execution = job.spec.execution.clone();
    // 测试模块内显式构造 fixture-only PreparedJob；不是生产 Core registration 凭据。
    let mut registry = ExecutionBackendRegistry::new();
    registry.register(launcher.descriptor().clone()).unwrap();
    job = registry.prepare_job(&job.authority, &job.request, job.spec).unwrap();
    ApprovedFixture { root: base, job, launcher }
}

async fn wait_stopped(fixture: &ApprovedFixture, handle: &BackendJobHandle) -> (i32, Vec<String>, Vec<String>) {
    for _ in 0..120 {
        match fixture.launcher.poll(handle).await {
            BackendJobPoll::Running => tokio::time::sleep(Duration::from_millis(100)).await,
            BackendJobPoll::Exited { code, artifacts, logs } => return (code, artifacts, logs),
            BackendJobPoll::Disconnected { detail } => panic!("unknown; retain original fixture/owner at {}: {detail}", fixture.root.display()),
        }
    }
    panic!("fixture remains unconfirmed; retain {}", fixture.root.display());
}

#[tokio::test]
#[ignore = "需要事先批准的本地 digest 镜像/runtime；不自动拉取，不是生产验证 lease"]
async fn real_container_identity_readonly_root_no_network_and_project_bytes() {
    assert!(std::env::var("EXM_HOST_PRIVATE_SENTINEL").is_ok_and(|value| !value.is_empty()),
        "显式 ignored 夹具必须先在宿主设置非凭据 canary，不能用空环境证明秘密未透传");
    let script = "test \"$(id -u):$(id -g)\" = 1001:1001 && test -z \"$EXM_HOST_PRIVATE_SENTINEL\" && test ! -S /var/run/docker.sock && ! touch /forbidden-root && test -z \"$(awk 'NR>1 {print}' /proc/net/route)\" && printf container-bytes > /workspace/result.txt";
    let fixture = approved_fixture(vec!["/bin/sh".into(), "-c".into(), script.into()], vec!["result.txt".into()]).await;
    let handle = fixture.start("job-real-isolation").await;
    let (code, artifacts, logs) = wait_stopped(&fixture, &handle).await;
    assert_eq!(code, 0);
    assert_eq!(artifacts, fixture.job.spec.artifacts);
    assert_eq!(tokio::fs::read(&artifacts[0]).await.unwrap(), b"container-bytes");
    assert!(logs.iter().any(|line| line.contains("original_container_inspect_and_project_bytes")));
    fixture.launcher.reap(&handle).await.unwrap();
    // 仅清理本用例成功创建的私有目录；任何失败均保留原文件及 owner 待核验。
    tokio::fs::remove_dir_all(&fixture.root).await.unwrap();
}

#[tokio::test]
#[ignore = "需要本地批准镜像与显式隔离执行；验证失败保留原容器，不自动重跑"]
async fn real_container_nonzero_exit_is_not_runtime_stdout_success() {
    let fixture = approved_fixture(vec!["/bin/sh".into(), "-c".into(), "printf 'Ready exitCode=0'; exit 17".into()], Vec::new()).await;
    let handle = fixture.start("job-real-exit17").await;
    assert_eq!(wait_stopped(&fixture, &handle).await.0, 17);
    fixture.launcher.reap(&handle).await.unwrap();
    tokio::fs::remove_dir_all(&fixture.root).await.unwrap();
}

#[tokio::test]
#[ignore = "需要本地批准镜像；显式 cancel 后核验同完整 ID/owner exited 并回收"]
async fn real_container_cancel_requires_independently_stopped_process_namespace() {
    let fixture = approved_fixture(vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()], Vec::new()).await;
    let handle = fixture.start("job-real-cancel").await;
    fixture.launcher.cancel(&handle).await.unwrap();
    assert_eq!(fixture.launcher.reap(&handle).await.unwrap().code, None);
    tokio::fs::remove_dir_all(&fixture.root).await.unwrap();
}

#[tokio::test]
#[ignore = "需要本地批准镜像；固定 PID1 timeout 硬限，不以 host sleep 作为完成证明"]
async fn real_container_deadline_keeps_unknown_and_never_replays_write() {
    let mut fixture = approved_fixture(vec!["/bin/sh".into(), "-c".into(), "printf once >> /workspace/once; sleep 30".into()], Vec::new()).await;
    fixture.job.spec.timeout_ms = 6_000;
    fixture.job.request.resources.timeout_ms = 6_000;
    fixture.job.selection.resources.timeout_ms = 6_000;
    let handle = fixture.start("job-real-deadline").await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert!(matches!(fixture.launcher.poll(&handle).await, BackendJobPoll::Disconnected { .. }));
    let outcome = fixture.launcher.reap(&handle).await.unwrap();
    assert_eq!(outcome.code, None);
    let bytes = tokio::fs::read(fixture.job.spec.execution.workspace.project_root.as_ref().map(PathBuf::from).unwrap().join("once")).await.unwrap();
    assert_eq!(bytes, b"once");
    tokio::fs::remove_dir_all(&fixture.root).await.unwrap();
}
