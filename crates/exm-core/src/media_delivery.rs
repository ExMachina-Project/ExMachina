//! Shared media evidence and user-confirmed delivery. A file is not proof that
//! it has been watched, played, published, or accepted by the user.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Component, Path};

mod inbound;
mod management;
mod service;
pub use inbound::{persist_bound_inbound_media, persist_inbound_media};
pub(crate) mod sources;
pub use management::MediaManagement;
pub(crate) use service::{valid_artifact, PersistedMedia};
pub use service::{
    MediaAction, MediaConnector, MediaConnectorDescriptor, MediaConnectorObservation,
    MediaConnectorReceipt, MediaConnectorTarget, MediaDecision, MediaDecisionRecord,
    MediaDeliveryInput, MediaDeliveryRecord, MediaDeliveryService, MediaDeliveryState,
    MediaDispatchOwner, MediaResourceLease,
};

pub const MEDIA_DELIVERY_VERSION: u16 = 1;
pub const MAX_MEDIA_BYTES: u64 = 64 * 1024 * 1024;

#[cfg(all(test, unix))]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    Document,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaArtifact {
    pub schema_version: u16,
    pub id: String,
    pub source_session: String,
    pub task_id: Option<String>,
    pub project_root: String,
    pub path: String,
    pub kind: MediaKind,
    pub mime_type: String,
    pub bytes: u64,
    pub sha256: String,
    pub validation: String,
    pub preview_capability: String,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaError {
    pub code: String,
    pub request_id: Option<String>,
    pub commit_unconfirmed: bool,
    #[serde(default)]
    pub delivery_unconfirmed: bool,
    #[serde(default)]
    pub action_may_have_completed: bool,
    #[serde(default)]
    pub replay_allowed: bool,
    pub retry_automatically: bool,
    pub error: String,
}

impl MediaError {
    pub(crate) fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.into(),
            request_id: None,
            commit_unconfirmed: false,
            delivery_unconfirmed: false,
            action_may_have_completed: false,
            replay_allowed: false,
            retry_automatically: false,
            error: crate::tools::redact_str(message),
        }
    }
    pub(crate) fn unknown(request: Option<&str>) -> Self {
        Self {
            code: "media_commit_unconfirmed".into(),
            request_id: request.map(str::to_owned),
            commit_unconfirmed: true,
            retry_automatically: false,
            delivery_unconfirmed: false,
            action_may_have_completed: true,
            replay_allowed: false,
            error: "媒体提交或外部结果未知；保留原请求与证据，不重发、不换连接器".into(),
        }
    }
    pub(crate) fn delivery(request: Option<&str>, action: bool) -> Self {
        Self { code: "media_delivery_unconfirmed".into(), request_id: request.map(str::to_owned),
            commit_unconfirmed: false, delivery_unconfirmed: true, action_may_have_completed: action,
            replay_allowed: false, retry_automatically: false,
            error: "原权限或来源在提交/读取后失效；旧正文未交付，真实存储事实保留。先显式核验，不重发、不换连接器".into() }
    }
}
impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.error)
    }
}
impl std::error::Error for MediaError {}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn inspect(
    session: &crate::types::Session,
    task: Option<String>,
    path: &str,
    declared: &str,
) -> Result<(MediaArtifact, Vec<u8>), MediaError> {
    inspect_with_source(session, task, path, declared, false)
}

pub(crate) fn inspect_artifact_for_task(
    session: &crate::types::Session,
    artifact: &MediaArtifact,
    task: &str,
) -> Result<(MediaArtifact, Vec<u8>), MediaError> {
    let declared = match &artifact.kind {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
        MediaKind::Document => "document",
        MediaKind::File => "file",
    };
    let (observed, bytes) = inspect(session, Some(task.to_owned()), &artifact.path, declared)?;
    if observed != *artifact {
        return Err(MediaError::new(
            "conflict",
            "产物字节、格式或来源摘要已变化；没有发布",
        ));
    }
    Ok((observed, bytes))
}

/// Only a persisted original-session inbound attachment may use the legacy
/// channel inbox directory; no event path or sidebar default sets this flag.
fn inspect_with_source(
    session: &crate::types::Session,
    task: Option<String>,
    path: &str,
    declared: &str,
    inbound: bool,
) -> Result<(MediaArtifact, Vec<u8>), MediaError> {
    let invalid = || {
        MediaError::new(
            "invalid_media",
            "产物路径、格式、大小或私域归属无效；未登记或发送",
        )
    };
    if !["file", "image", "voice", "audio", "video", "document"].contains(&declared) {
        return Err(invalid());
    }
    let workspace = session.workspace.as_ref().ok_or_else(|| {
        MediaError::new("unsupported", "旧会话没有冻结项目，不能推断媒体所属项目")
    })?;
    if path.len() > 512
        || path.contains('\\')
        || path.contains(':')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
    {
        return Err(invalid());
    }
    let parts = Path::new(path)
        .components()
        .map(|part| match part {
            Component::Normal(name) => name.to_str().ok_or_else(invalid),
            _ => Err(invalid()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if parts.is_empty()
        || parts
            .iter()
            .any(|name| crate::context_files::is_sensitive_name(name))
    {
        return Err(invalid());
    }
    // Dot/control directories are not an implicit materials-read grant.
    let allowed_control_directory = [
        ".exmachina/outbox/",
        ".exmachina/screenshots/",
        ".exmachina/mcp-images/",
        ".exmachina/inbox/devices/",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
        || (inbound && path.starts_with(".exmachina/inbox/"));
    if parts.iter().skip(1).any(|name| name.starts_with('.'))
        || (parts[0].starts_with('.') && !allowed_control_directory)
    {
        return Err(invalid());
    }
    for prefix in [".exmachina/mcp-images/", ".exmachina/inbox/devices/"] {
        if let Some(suffix) = path.strip_prefix(prefix) {
            let (owner, _) = suffix.split_once('/').ok_or_else(invalid)?;
            if owner != crate::mcp::image_session_key(&session.id) {
                return Err(invalid());
            }
        }
    }
    let root = crate::workspace::pinned(workspace).map_err(|_| invalid())?;
    // Reuse the descriptor-relative, no-symlink bounded reader used by devices.
    // This helper does not enable or contact a device.
    let bytes =
        crate::device::read_audio_asset(&root, path, MAX_MEDIA_BYTES).map_err(|_| invalid())?;
    if bytes.is_empty() {
        return Err(invalid());
    }
    let extension = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (kind, mime, preview, duration) = match extension.as_str() {
        "png" | "jpg" | "jpeg" => {
            let format = image::guess_format(&bytes).map_err(|_| invalid())?;
            let expected = if extension == "png" {
                image::ImageFormat::Png
            } else {
                image::ImageFormat::Jpeg
            };
            if format != expected {
                return Err(invalid());
            }
            let mut reader = image::ImageReader::with_format(std::io::Cursor::new(&bytes), format);
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(8192);
            limits.max_image_height = Some(8192);
            limits.max_alloc = Some(64 * 1024 * 1024);
            reader.limits(limits);
            reader.decode().map_err(|_| invalid())?;
            (
                MediaKind::Image,
                if extension == "png" {
                    "image/png"
                } else {
                    "image/jpeg"
                },
                "inline_image",
                None,
            )
        }
        "gif" | "webp" | "bmp" => {
            return Err(MediaError::new(
                "missing_dependency",
                "当前媒体验证器没有此图像格式的完整解码后端；不冒充有效预览",
            ))
        }
        "wav" | "mp3" => {
            if extension == "wav" && !bytes.starts_with(b"RIFF")
                || extension == "mp3" && bytes.starts_with(b"RIFF")
            {
                return Err(invalid());
            }
            let duration = crate::device::audio_duration_ms(&bytes).map_err(|_| invalid())?;
            (
                MediaKind::Audio,
                if extension == "wav" {
                    "audio/wav"
                } else {
                    "audio/mpeg"
                },
                "download_not_played",
                Some(duration),
            )
        }
        "mp4" => {
            validate_mp4(&bytes)?;
            (MediaKind::Video, "video/mp4", "download_not_watched", None)
        }
        "pdf" => {
            let end = bytes.iter().rposition(|byte| !byte.is_ascii_whitespace());
            if !bytes.starts_with(b"%PDF-")
                || end.is_none_or(|end| !bytes[..=end].ends_with(b"%%EOF"))
            {
                return Err(invalid());
            }
            (
                MediaKind::Document,
                "application/pdf",
                "download_renderer_unverified",
                None,
            )
        }
        "docx" | "xlsx" | "pptx" | "zip" => {
            validate_zip(&bytes, &extension)?;
            let mime = match extension.as_str() {
                "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "pptx" => {
                    "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                }
                _ => "application/zip",
            };
            (
                if extension == "zip" {
                    MediaKind::File
                } else {
                    MediaKind::Document
                },
                mime,
                "download_renderer_unverified",
                None,
            )
        }
        "txt" | "log" | "md" | "csv" | "json" | "svg" => {
            let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
            if text.contains('\0') {
                return Err(invalid());
            }
            if extension == "json" {
                serde_json::from_str::<serde_json::Value>(text).map_err(|_| invalid())?;
            }
            if extension == "svg" && (!text.contains("<svg") || !text.contains("</svg>")) {
                return Err(invalid());
            }
            // SVG/HTML-like content is never executed inline by this contract.
            (
                MediaKind::Document,
                "text/plain; charset=utf-8",
                "download_only",
                None,
            )
        }
        _ => (
            MediaKind::File,
            "application/octet-stream",
            "download_only",
            None,
        ),
    };
    if matches!(declared, "image") && kind != MediaKind::Image
        || matches!(declared, "voice" | "audio") && kind != MediaKind::Audio
        || declared == "video" && kind != MediaKind::Video
        || declared == "document" && kind != MediaKind::Document
    {
        return Err(invalid());
    }
    let sha256 = digest(&bytes);
    let validation = match extension.as_str() {
        "png" | "jpg" | "jpeg" => "bounded_image_decode_checked_not_content_reviewed",
        "wav" | "mp3" => "audio_frames_duration_checked_not_played",
        "mp4" => "container_structure_checked_not_decoded_or_watched",
        "pdf" => "header_footer_checked_renderer_unavailable",
        "docx" | "xlsx" | "pptx" | "zip" => "archive_directory_checked_renderer_unavailable",
        "txt" | "log" | "md" | "csv" | "json" | "svg" => {
            "utf8_structure_checked_not_content_reviewed"
        }
        _ => "bounded_file_only_uninterpreted",
    };
    let id = digest(
        &serde_json::to_vec(&(&session.id, &task, workspace, path, &sha256))
            .map_err(|_| invalid())?,
    );
    Ok((
        MediaArtifact {
            schema_version: MEDIA_DELIVERY_VERSION,
            id,
            source_session: session.id.clone(),
            task_id: task,
            project_root: workspace.clone(),
            path: path.into(),
            kind,
            mime_type: mime.into(),
            bytes: bytes.len() as u64,
            sha256,
            validation: validation.into(),
            preview_capability: preview.into(),
            duration_ms: duration,
        },
        bytes,
    ))
}

fn validate_mp4(bytes: &[u8]) -> Result<(), MediaError> {
    let invalid = || MediaError::new("invalid_media", "MP4容器损坏或缺少必要块；没有声称已观看");
    let mut at = 0usize;
    let mut blocks = 0usize;
    let mut found = [false; 3];
    while at < bytes.len() {
        let head = bytes.get(at..at + 8).ok_or_else(invalid)?;
        let size = u32::from_be_bytes(head[..4].try_into().map_err(|_| invalid())?);
        let (size, header) = if size == 1 {
            let large = bytes.get(at + 8..at + 16).ok_or_else(invalid)?;
            (
                usize::try_from(u64::from_be_bytes(large.try_into().map_err(|_| invalid())?))
                    .map_err(|_| invalid())?,
                16,
            )
        } else if size == 0 {
            (bytes.len() - at, 8)
        } else {
            (size as usize, 8)
        };
        if size < header || at.checked_add(size).is_none_or(|end| end > bytes.len()) {
            return Err(invalid());
        }
        match &head[4..8] {
            b"ftyp" if size >= 16 => found[0] = true,
            b"moov" if size > header => found[1] = true,
            b"mdat" if size > header => found[2] = true,
            _ => {}
        }
        at += size;
        blocks += 1;
        if blocks > 65_536 {
            return Err(invalid());
        }
    }
    if !found.into_iter().all(|v| v) {
        return Err(invalid());
    }
    Ok(())
}

fn validate_zip(bytes: &[u8], extension: &str) -> Result<(), MediaError> {
    let invalid = || {
        MediaError::new(
            "invalid_media",
            "ZIP/Office容器目录无效、加密或必要部件缺失；不会解压或执行宏",
        )
    };
    if !bytes.starts_with(b"PK\x03\x04") {
        return Err(invalid());
    }
    let end = (bytes.len().saturating_sub(65_557)..bytes.len().saturating_sub(21))
        .rev()
        .find(|at| bytes.get(*at..*at + 4) == Some(b"PK\x05\x06"))
        .ok_or_else(invalid)?;
    let footer = bytes.get(end..end + 22).ok_or_else(invalid)?;
    let short = |slice: &[u8]| u16::from_le_bytes([slice[0], slice[1]]) as usize;
    let word = |slice: &[u8]| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize;
    let count = short(&footer[10..12]);
    let size = word(&footer[12..16]);
    let mut at = word(&footer[16..20]);
    if footer[4..8] != [0; 4]
        || short(&footer[8..10]) != count
        || count == 0
        || count > 2048
        || at.checked_add(size) != Some(end)
        || end + 22 + short(&footer[20..22]) != bytes.len()
    {
        return Err(invalid());
    }
    let mut names = std::collections::BTreeSet::new();
    for _ in 0..count {
        let entry = bytes.get(at..at + 46).ok_or_else(invalid)?;
        if &entry[..4] != b"PK\x01\x02" || short(&entry[8..10]) & 1 != 0 {
            return Err(invalid());
        }
        let n = short(&entry[28..30]);
        let extra = short(&entry[30..32]);
        let comment = short(&entry[32..34]);
        let name = std::str::from_utf8(bytes.get(at + 46..at + 46 + n).ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        if name.starts_with('/')
            || name.contains('\\')
            || name.split('/').any(|part| part == "..")
            || !names.insert(name)
        {
            return Err(invalid());
        }
        let local = word(&entry[42..46]);
        if local >= end.saturating_sub(size) || bytes.get(local..local + 4) != Some(b"PK\x03\x04") {
            return Err(invalid());
        }
        at = at
            .checked_add(46 + n + extra + comment)
            .filter(|at| *at <= end)
            .ok_or_else(invalid)?;
    }
    let required = match extension {
        "docx" => Some("word/document.xml"),
        "xlsx" => Some("xl/workbook.xml"),
        "pptx" => Some("ppt/presentation.xml"),
        _ => None,
    };
    if at != end
        || required
            .is_some_and(|name| !names.contains(name) || !names.contains("[Content_Types].xml"))
    {
        return Err(invalid());
    }
    Ok(())
}
