//! Shared command wire schemas and Core-produced examples for every entry.
use super::{Endpoint, Value};
use exm_core::command::*;
use serde::Serialize;
use serde_json::json;

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
}
fn reference(name: &str) -> Value {
    json!({"$ref":format!("#/components/schemas/{name}")})
}
fn array(items: Value) -> Value {
    json!({"type":"array","items":items})
}
fn variants(values: impl Serialize) -> Value {
    json!({"type":"string","enum":values})
}
fn nullable(schema: Value) -> Value {
    json!({"anyOf":[schema,{"type":"null"}]})
}
fn entries() -> [CommandEntry; 6] {
    [
        CommandEntry::Cli,
        CommandEntry::Tui,
        CommandEntry::Chat,
        CommandEntry::WebUi,
        CommandEntry::Http,
        CommandEntry::Plugin,
    ]
}
fn errors() -> [CommandErrorCategory; 10] {
    [
        CommandErrorCategory::Forbidden,
        CommandErrorCategory::Unsupported,
        CommandErrorCategory::Conflict,
        CommandErrorCategory::InvalidArgs,
        CommandErrorCategory::VersionMismatch,
        CommandErrorCategory::NotFound,
        CommandErrorCategory::Unavailable,
        CommandErrorCategory::ApprovalRequired,
        CommandErrorCategory::RateLimited,
        CommandErrorCategory::Internal,
    ]
}
fn actor() -> CommandActor {
    CommandActor {
        id: "contract-user".into(),
        kind: CommandActorKind::User,
        roles: vec!["owner".into()],
    }
}
fn request(entry: CommandEntry) -> CommandRequest {
    CommandRequest {
        protocol_version: COMMAND_PROTOCOL_VERSION,
        request_id: "contract-request".into(),
        command: "model.use".into(),
        command_version: 1,
        args: json!({"profileId":"fixture-profile"}),
        session: Some("fixture-session".into()),
        project: Some("fixture-project".into()),
        flow: Some("fixture-flow".into()),
        actor: actor(),
        entry,
        mode: CommandExecutionMode::Preview,
        output_format: CommandOutputFormat::Json,
    }
}

pub(super) fn schemas() -> Value {
    let text = json!({"type":"string"});
    let boolean = json!({"type":"boolean"});
    let version = json!({"type":"integer","const":COMMAND_PROTOCOL_VERSION});
    let mut schemas = json!({
        "CommandEntry":variants(entries()),
        "CommandScope":variants([CommandScope::Global,CommandScope::Project,CommandScope::Session,CommandScope::Flow]),
        "CommandPermission":variants([CommandPermission::Read,CommandPermission::Write,CommandPermission::Control,
            CommandPermission::Approve,CommandPermission::Configure,CommandPermission::ExternalEffect,CommandPermission::Admin]),
        "CommandSideEffect":variants([CommandSideEffect::None,CommandSideEffect::SessionState,CommandSideEffect::ProjectState,
            CommandSideEffect::ExecutionControl,CommandSideEffect::Approval,CommandSideEffect::ExternalEffect]),
        "CommandOutputFormat":variants([CommandOutputFormat::Human,CommandOutputFormat::Json]),
        "CommandErrorCategory":variants(errors()),
        "CommandStatus":variants([CommandStatus::Succeeded,CommandStatus::Accepted,CommandStatus::Pending,
            CommandStatus::Rejected,CommandStatus::Failed]),
        "CapabilityStatus":variants([CapabilityStatus::Available,CapabilityStatus::Unavailable,CapabilityStatus::Forbidden,
            CapabilityStatus::Unverified,CapabilityStatus::Disabled,CapabilityStatus::MissingDependency]),
        "CommandAvailabilityReason":variants([CommandAvailabilityReason::UnsupportedEntry,CommandAvailabilityReason::ForbiddenPermission,
            CommandAvailabilityReason::MissingScope,CommandAvailabilityReason::MissingCapability,
            CommandAvailabilityReason::CapabilityUnavailable,CommandAvailabilityReason::CapabilityUnverified,
            CommandAvailabilityReason::CapabilityDisabled,CommandAvailabilityReason::MissingDependency,CommandAvailabilityReason::Deprecated]),
        "CommandActor":object(json!({"id":text,"kind":variants([CommandActorKind::User,CommandActorKind::Service,
            CommandActorKind::Agent,CommandActorKind::System]),"roles":array(text.clone())}), &["id","kind","roles"]),
        "CommandDescriptor":object(json!({"protocolVersion":version,"name":text,"aliases":array(text.clone()),
            "version":{"type":"integer","minimum":1},"summary":text,"usage":text,"argumentSchema":{"type":"object"},
            "scope":reference("CommandScope"),"permissions":array(reference("CommandPermission")),
            "sideEffect":reference("CommandSideEffect"),"entries":array(reference("CommandEntry")),
            "outputFormats":array(reference("CommandOutputFormat")),"errorCategories":array(reference("CommandErrorCategory")),
            "requiredCapabilities":array(text.clone()),"owner":text,"deprecated":boolean,"replacement":text}),
            &["protocolVersion","name","version","summary","usage","argumentSchema","scope","permissions","sideEffect",
                "entries","outputFormats","errorCategories","requiredCapabilities","owner","deprecated"]),
        "CommandRequest":object(json!({"protocolVersion":version,"requestId":text,"command":text,
            "commandVersion":{"type":"integer","minimum":1},"args":{},"session":text,"project":text,"flow":text,
            "actor":reference("CommandActor"),"entry":reference("CommandEntry"),
            "mode":variants([CommandExecutionMode::Execute,CommandExecutionMode::Preview]),"outputFormat":reference("CommandOutputFormat")}),
            &["protocolVersion","requestId","command","commandVersion","args","actor","entry","mode","outputFormat"]),
        "CommandError":object(json!({"category":reference("CommandErrorCategory"),"message":text,"details":{}}),&["category","message"]),
        "CommandEvent":object(json!({"kind":text,"data":{}}),&["kind","data"]),
        "CommandAuditReceipt":object(json!({"eventId":text,"occurredAt":text}),&["eventId","occurredAt"]),
        "CommandNextAction":object(json!({"command":text,"label":text,"args":{}}),&["command","label","args"]),
        "CommandResult":object(json!({"protocolVersion":version,"requestId":text,"command":text,
            "status":reference("CommandStatus"),"ok":boolean,"data":{},"error":reference("CommandError"),
            "events":array(reference("CommandEvent")),"audit":reference("CommandAuditReceipt"),"nextAction":reference("CommandNextAction")}),
            &["protocolVersion","requestId","command","status","ok","data"]),
        "CapabilityItem":object(json!({"name":text,"status":reference("CapabilityStatus"),"reason":text}),&["name","status"]),
        "CapabilitySnapshot":object(json!({"protocolVersion":version,"snapshotId":text,"generatedAt":text,
            "entry":reference("CommandEntry"),"actor":reference("CommandActor"),"session":text,"project":text,"flow":text,
            "capabilities":array(reference("CapabilityItem")),"commands":array(text.clone())}),
            &["protocolVersion","snapshotId","generatedAt","entry","actor","capabilities","commands"]),
        "CommandRegistryDiagnostic":object(json!({"severity":variants([CommandDiagnosticSeverity::Warning,CommandDiagnosticSeverity::Error]),
            "category":reference("CommandErrorCategory"),"code":text,"command":text,"alias":text,"message":text,"replacement":text}),
            &["severity","category","code","command","message"]),
        "CommandDirectoryEntry":object(json!({"descriptor":reference("CommandDescriptor"),"executable":boolean,
            "unavailableReason":reference("CommandAvailabilityReason"),"replacement":text}),&["descriptor","executable"]),
        "CommandDirectorySnapshot":object(json!({"protocolVersion":version,"entries":array(reference("CommandDirectoryEntry")),
            "diagnostics":array(reference("CommandRegistryDiagnostic"))}),&["protocolVersion","entries","diagnostics"])
    });
    // Examples use public serializers, including omission and redaction rules.
    schemas["CommandDescriptor"]["examples"] = json!(builtin_command_descriptors());
    schemas["CommandRequest"]["examples"] = json!(entries().map(request));
    let requests = entries().map(request);
    let mut results = Vec::new();
    for request in &requests {
        let mut result =
            CommandResult::success(request, CommandStatus::Pending, json!({"preview":true}));
        result.events.push(CommandEvent {
            kind: "command.previewed".into(),
            data: json!({"apiKey":"synthetic-secret"}),
        });
        result.audit = Some(CommandAuditReceipt {
            event_id: "fixture-audit".into(),
            occurred_at: "2026-12-30T00:00:00Z".into(),
        });
        result.next_action = Some(CommandNextAction {
            command: "model.list".into(),
            label: "Inspect profiles".into(),
            args: json!({}),
        });
        results.push(result);
    }
    for category in errors() {
        results.push(CommandResult::failure(
            &requests[0],
            category,
            "Fixture rejection",
            Some(json!({"apiKey":"synthetic-secret"})),
        ));
    }
    results.push(CommandResult::success(
        &requests[0],
        CommandStatus::Succeeded,
        Value::Null,
    ));
    schemas["CommandResult"]["examples"] = json!(results);
    let registry = CommandRegistry::with_builtins().expect("valid built-in directory");
    let directories: Vec<_> = entries()
        .map(|entry| {
            registry.query(&CommandDirectoryQuery {
                protocol_version: COMMAND_PROTOCOL_VERSION,
                entry,
                actor: actor(),
                scope: None,
                session: Some("fixture-session".into()),
                project: Some("fixture-project".into()),
                flow: None,
                capabilities: Vec::new(),
                include_deprecated: false,
            })
        })
        .into_iter()
        .collect();
    let capabilities: Vec<_> = entries()
        .into_iter()
        .zip(&directories)
        .map(|(entry, directory)| CapabilitySnapshot {
            protocol_version: COMMAND_PROTOCOL_VERSION,
            snapshot_id: "fixture-snapshot".into(),
            generated_at: "2026-12-30T00:00:00Z".into(),
            entry,
            actor: actor(),
            session: Some("fixture-session".into()),
            project: None,
            flow: None,
            capabilities: vec![CapabilityItem {
                name: "commands.directory".into(),
                status: CapabilityStatus::Available,
                reason: None,
            }],
            commands: directory
                .entries
                .iter()
                .filter(|item| item.executable)
                .map(|item| item.descriptor.name.clone())
                .collect(),
        })
        .collect();
    schemas["CapabilitySnapshot"]["examples"] = json!(capabilities);
    schemas["CommandDirectorySnapshot"]["examples"] = json!([directories[4]]);
    add_task_environment(&mut schemas);
    schemas
}

fn add_task_environment(schemas: &mut Value) {
    use exm_core::capabilities::*;
    let text = json!({"type":"string"});
    let boolean = json!({"type":"boolean"});
    schemas["TaskCapabilityStatus"] = variants([
        TaskCapabilityStatus::Ready,
        TaskCapabilityStatus::Unverified,
        TaskCapabilityStatus::MissingDependency,
        TaskCapabilityStatus::NotConfigured,
        TaskCapabilityStatus::Disabled,
        TaskCapabilityStatus::Forbidden,
        TaskCapabilityStatus::Failed,
    ]);
    schemas["TaskCapability"] = object(
        json!({"name":text,"status":reference("TaskCapabilityStatus"),
        "callable":boolean,"detected":nullable(boolean.clone()),"verified":boolean,"reason":text,
        "remediation":nullable(text.clone())}),
        &[
            "name",
            "status",
            "callable",
            "detected",
            "verified",
            "reason",
            "remediation",
        ],
    );
    schemas["TaskExecutionIdentity"] = object(
        json!({"configured":boolean,
        "uid":nullable(json!({"type":"integer","minimum":0,"maximum":u32::MAX})),
        "gid":nullable(json!({"type":"integer","minimum":0,"maximum":u32::MAX})),"home":nullable(text.clone())}),
        &["configured", "uid", "gid", "home"],
    );
    schemas["TaskCapabilitySnapshot"] = object(
        json!({"schemaVersion":{"type":"integer","const":1},
        "executionIdentity":reference("TaskExecutionIdentity"),"project":nullable(text),
        "capabilities":array(reference("TaskCapability"))}),
        &[
            "schemaVersion",
            "executionIdentity",
            "project",
            "capabilities",
        ],
    );
    let example = TaskCapabilitySnapshot {
        schema_version: 1,
        execution_identity: TaskExecutionIdentity {
            configured: false,
            uid: None,
            gid: None,
            home: None,
        },
        project: None,
        capabilities: vec![TaskCapability {
            name: "runtime.browser".into(),
            status: TaskCapabilityStatus::Unverified,
            callable: false,
            detected: Some(true),
            verified: false,
            reason: "Fixture declaration has no runtime acceptance".into(),
            remediation: None,
        }],
    };
    schemas["TaskCapabilitySnapshot"]["examples"] = json!([example]);
    let mut http = schemas["CapabilitySnapshot"].clone();
    let mut example = http["examples"][4].clone();
    example["taskEnvironment"] = schemas["TaskCapabilitySnapshot"]["examples"][0].clone();
    http["examples"] = json!([example]);
    http["properties"]["entry"] = json!({"const":"http"});
    http["properties"]["taskEnvironment"] = reference("TaskCapabilitySnapshot");
    http["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("taskEnvironment"));
    schemas["HttpCapabilitySnapshot"] = http;
}

pub(super) fn describe(mut endpoint: Endpoint) -> Endpoint {
    if endpoint.method == "get" && endpoint.path == "/api/commands" {
        return endpoint.json_response(
            "CommandDirectorySnapshot",
            json!({"protocolVersion":1,"entries":[],"diagnostics":[]}),
        );
    }
    if endpoint.method == "get" && endpoint.path == "/api/capabilities" {
        endpoint.response =
            Some(json!({"application/json":{"schema":reference("HttpCapabilitySnapshot")}}));
    }
    endpoint
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn check_fields(schema: &Value, value: &Value) {
        let fields = schema["properties"].as_object().unwrap();
        for key in value.as_object().unwrap().keys() {
            assert!(fields.contains_key(key), "missing schema field {key}");
        }
        for key in schema["required"].as_array().unwrap() {
            assert!(
                value.get(key.as_str().unwrap()).is_some(),
                "missing required field {key}"
            );
        }
    }

    #[test]
    fn command_contract_examples_use_actual_core_serializers_for_every_entry() {
        let schemas = schemas();
        for name in [
            "CommandDescriptor",
            "CommandRequest",
            "CommandResult",
            "CapabilitySnapshot",
            "CommandDirectorySnapshot",
            "TaskCapabilitySnapshot",
            "HttpCapabilitySnapshot",
        ] {
            for value in schemas[name]["examples"].as_array().unwrap() {
                check_fields(&schemas[name], value);
            }
        }
        let expected: BTreeSet<_> = entries()
            .into_iter()
            .map(|entry| {
                serde_json::to_value(entry)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        for name in ["CommandRequest", "CapabilitySnapshot"] {
            let actual: BTreeSet<_> = schemas[name]["examples"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value["entry"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(actual, expected);
        }
        assert_eq!(
            schemas["CommandErrorCategory"]["enum"]
                .as_array()
                .unwrap()
                .len(),
            10
        );
        let wire = schemas["CommandResult"]["examples"].to_string();
        assert!(!wire.contains("synthetic-secret"));
        let minimal = schemas["CommandResult"]["examples"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert!(
            minimal.get("events").is_none(),
            "empty events use the real serializer's omission rule"
        );
    }

    #[test]
    fn directory_response_uses_shared_schema_without_adding_execution_routes() {
        let doc = super::super::generate();
        assert_eq!(
            doc["paths"]["/api/commands"]["get"]["responses"]["200"]["content"]["application/json"]
                ["schema"]["$ref"],
            "#/components/schemas/CommandDirectorySnapshot"
        );
        assert!(doc["paths"]["/api/commands"].get("post").is_none());
        assert!(doc["paths"].get("/api/commands/execute").is_none());
    }
}
