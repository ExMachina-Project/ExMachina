//! Bounded media validation. Unknown duration is not treated as zero.
use super::*;
use std::io::Cursor;

/// 设备单帧必须能继续走既有会话视觉读取链；不扩大共享 MCP 图像上限。
pub(crate) fn capture_byte_limit(config: &crate::config::DeviceConnectivityConfig) -> u64 {
    config
        .max_image_bytes
        .min(crate::mcp::MAX_MCP_IMAGE_BYTES as u64)
}

pub(super) fn bounded_config(
    config: crate::config::DeviceConnectivityConfig,
) -> crate::config::DeviceConnectivityConfig {
    let mut config = config.bounded();
    config.max_image_bytes = capture_byte_limit(&config);
    config
}

/// 未发布文件在任何失败路径清除；Drop不授予再次采集/播放权。
pub(crate) struct StoredCapture {
    path: String,
    committed: bool,
    #[cfg(unix)]
    directory: std::fs::File,
    #[cfg(unix)]
    name: std::ffi::CString,
}
impl StoredCapture {
    pub(crate) fn path(&self) -> &str {
        &self.path
    }
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}
impl Drop for StoredCapture {
    fn drop(&mut self) {
        if !self.committed {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: 原目录句柄与CString均由此对象持有，不重新解析外部路径。
                let _ =
                    unsafe { libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0) };
                let _ = self.directory.sync_all();
            }
        }
    }
}

/// 从冻结项目目录句柄逐段创建/打开inbox；不沿符号链接落盘。
#[cfg(unix)]
pub(crate) fn persist_capture(
    root: &std::path::Path,
    session: &str,
    capture: &DeviceCapture,
) -> Result<StoredCapture, DeviceError> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::{
        io::Write,
        os::fd::{AsRawFd, FromRawFd},
    };
    let mut directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)
        .map_err(|_| invalid())?;
    let owner = crate::mcp::image_session_key(session);
    for component in [".exmachina", "inbox", "devices", owner.as_str()] {
        let name = std::ffi::CString::new(component).map_err(|_| invalid())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: CString与父目录句柄在系统调用期间有效，fd只交给一个File管理。
        let mut fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound {
            let made = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) };
            if made != 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(invalid());
            }
            directory.sync_all().map_err(|_| invalid())?;
            fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        }
        if fd < 0 {
            return Err(invalid());
        }
        directory = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    let extension = if capture.mime_type == "image/png" {
        "png"
    } else {
        "jpg"
    };
    let file_name = format!("device-{}.{}", uuid::Uuid::new_v4(), extension);
    let name = std::ffi::CString::new(file_name.as_str()).map_err(|_| invalid())?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(invalid());
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    if file
        .write_all(&capture.bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| directory.sync_all())
        .is_err()
    {
        let _ = unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) };
        return Err(invalid());
    }
    Ok(StoredCapture {
        path: format!(".exmachina/inbox/devices/{owner}/{file_name}"),
        committed: false,
        directory,
        name,
    })
}

#[cfg(not(unix))]
pub(crate) fn persist_capture(
    _: &std::path::Path,
    _: &str,
    _: &DeviceCapture,
) -> Result<StoredCapture, DeviceError> {
    Err(DeviceError::new(
        DeviceErrorCategory::Unsupported,
        "当前宿主缺少受控设备图像落盘后端",
    ))
}

fn invalid() -> DeviceError {
    DeviceError::new(
        DeviceErrorCategory::InvalidMedia,
        "媒体无效、截断或无法证明完整时长/尺寸",
    )
}

/// Open every component relative to a pinned directory descriptor; no symlink traversal.
#[cfg(unix)]
pub(crate) fn read_audio_asset(
    root: &std::path::Path,
    asset: &str,
    max: u64,
) -> Result<Vec<u8>, DeviceError> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    let parts = std::path::Path::new(asset)
        .components()
        .map(|part| match part {
            std::path::Component::Normal(value) => value.to_str().ok_or_else(invalid),
            _ => Err(invalid()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if parts.is_empty() {
        return Err(invalid());
    }
    use std::os::unix::fs::OpenOptionsExt;
    let mut handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)
        .map_err(|_| invalid())?;
    for (index, part) in parts.iter().enumerate() {
        let name = std::ffi::CString::new(*part).map_err(|_| invalid())?;
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK
            | if index + 1 == parts.len() {
                0
            } else {
                libc::O_DIRECTORY
            };
        // SAFETY: parent File and CString stay alive throughout openat; returned fd is owned once.
        let fd = unsafe { libc::openat(handle.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(invalid());
        }
        handle = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    let metadata = handle.metadata().map_err(|_| invalid())?;
    if !metadata.is_file() || metadata.len() > max {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    handle
        .take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.len() as u64 > max {
        return Err(invalid());
    }
    Ok(bytes)
}

#[cfg(not(unix))]
pub(crate) fn read_audio_asset(
    _: &std::path::Path,
    _: &str,
    _: u64,
) -> Result<Vec<u8>, DeviceError> {
    Err(DeviceError::new(
        DeviceErrorCategory::Unsupported,
        "当前宿主缺少受控设备媒体文件读取后端",
    ))
}

pub(crate) fn validate_capture(
    capture: &DeviceCapture,
    config: &crate::config::DeviceConnectivityConfig,
    ctx: &DeviceRequestContext,
    device: &str,
) -> Result<(), DeviceError> {
    if capture.bytes.len() as u64 > capture_byte_limit(config) {
        return Err(DeviceError::new(
            DeviceErrorCategory::LimitExceeded,
            "图像大小超过设备/原会话视觉链的有效上限",
        ));
    }
    if capture.receipt.request_id != ctx.request_id
        || capture.receipt.device_id != device
        || capture.receipt.status != DeviceStatus::Connected
        || !capture.receipt.activity_complete
        || capture.receipt.bytes != Some(capture.bytes.len())
    {
        return Err(invalid());
    }
    let format = image::guess_format(&capture.bytes).map_err(|_| invalid())?;
    let mime = match format {
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::Png => "image/png",
        _ => return Err(invalid()),
    };
    if capture.mime_type != mime {
        return Err(invalid());
    }
    let (width, height) = image::ImageReader::with_format(Cursor::new(&capture.bytes), format)
        .into_dimensions()
        .map_err(|_| invalid())?;
    if width == 0 || height == 0 || width > config.max_image_edge || height > config.max_image_edge
    {
        return Err(DeviceError::new(
            DeviceErrorCategory::LimitExceeded,
            "图像尺寸超过设备上限",
        ));
    }
    // Decode only after bounding dimensions; reject partial/corrupt payloads before publication.
    let mut reader = image::ImageReader::with_format(Cursor::new(&capture.bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(config.max_image_edge);
    limits.max_image_height = Some(config.max_image_edge);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().map_err(|_| invalid())?;
    Ok(())
}

pub(crate) fn audio_duration_ms(bytes: &[u8]) -> Result<u64, DeviceError> {
    if bytes.starts_with(b"RIFF") {
        if bytes.len() < 12
            || &bytes[8..12] != b"WAVE"
            || u32::from_le_bytes(bytes[4..8].try_into().map_err(|_| invalid())?) as usize + 8
                != bytes.len()
        {
            return Err(invalid());
        }
        let mut at = 12usize;
        let mut rate = None;
        let mut data = None;
        while at.checked_add(8).is_some_and(|end| end <= bytes.len()) {
            let length =
                u32::from_le_bytes(bytes[at + 4..at + 8].try_into().map_err(|_| invalid())?)
                    as usize;
            let end = at
                .checked_add(8)
                .and_then(|n| n.checked_add(length))
                .ok_or_else(invalid)?;
            if end > bytes.len() {
                return Err(invalid());
            }
            match &bytes[at..at + 4] {
                b"fmt " if length >= 16 && rate.is_none() => {
                    let body = &bytes[at + 8..end];
                    let codec = u16::from_le_bytes([body[0], body[1]]);
                    let channels = u16::from_le_bytes([body[2], body[3]]) as u32;
                    let hz = u32::from_le_bytes(body[4..8].try_into().map_err(|_| invalid())?);
                    let declared =
                        u32::from_le_bytes(body[8..12].try_into().map_err(|_| invalid())?);
                    let align = u16::from_le_bytes([body[12], body[13]]) as u32;
                    let bits = u16::from_le_bytes([body[14], body[15]]) as u32;
                    if !matches!(codec, 1 | 3)
                        || !(1..=8).contains(&channels)
                        || !(8000..=192000).contains(&hz)
                        || !matches!(bits, 8 | 16 | 24 | 32)
                        || align != channels * (bits / 8)
                        || declared != hz * align
                    {
                        return Err(invalid());
                    }
                    rate = Some((declared as u64, align as usize));
                }
                b"data" if data.is_none() => data = Some(length),
                b"fmt " | b"data" => return Err(invalid()),
                _ => {}
            }
            at = end.checked_add(length & 1).ok_or_else(invalid)?;
        }
        let (rate, align) = rate.ok_or_else(invalid)?;
        let length = data.ok_or_else(invalid)?;
        if at != bytes.len() || length == 0 || length % align != 0 {
            return Err(invalid());
        }
        return Ok((length as u64 * 1000).div_ceil(rate));
    }
    // MPEG Layer III frame walk (VBR included), with bounded ID3 metadata; never estimate from file size.
    let mut at = 0usize;
    if bytes.starts_with(b"ID3") {
        if bytes.len() < 10 || bytes[6..10].iter().any(|v| v & 128 != 0) {
            return Err(invalid());
        }
        let size = bytes[6..10]
            .iter()
            .fold(0usize, |n, byte| (n << 7) | *byte as usize);
        at = 10 + size + if bytes[5] & 0x10 != 0 { 10 } else { 0 };
        if at > bytes.len() {
            return Err(invalid());
        }
    }
    let mut micros = 0u64;
    let mut frames = 0usize;
    while at < bytes.len() {
        if bytes.len() - at == 128 && &bytes[at..at + 3] == b"TAG" {
            at = bytes.len();
            break;
        }
        let head: [u8; 4] = bytes
            .get(at..at + 4)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?;
        let version = (head[1] >> 3) & 3;
        let index = (head[2] >> 4) as usize;
        let sample = ((head[2] >> 2) & 3) as usize;
        if head[0] != 255
            || head[1] & 224 != 224
            || (head[1] >> 1) & 3 != 1
            || version == 1
            || index == 0
            || index == 15
            || sample == 3
        {
            return Err(invalid());
        }
        let bitrates = if version == 3 {
            [
                0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
            ]
        } else {
            [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160]
        };
        let hz = [44100u64, 48000, 32000][sample]
            / match version {
                3 => 1,
                2 => 2,
                _ => 4,
            };
        let samples = if version == 3 { 1152 } else { 576 };
        let factor = if version == 3 { 144 } else { 72 };
        let length =
            (factor * bitrates[index] as u64 * 1000 / hz + ((head[2] >> 1) & 1) as u64) as usize;
        at = at
            .checked_add(length)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(invalid)?;
        micros = micros.saturating_add((samples * 1_000_000u64).div_ceil(hz));
        frames += 1;
    }
    if frames == 0 || at != bytes.len() {
        return Err(invalid());
    }
    Ok(micros.div_ceil(1000))
}
