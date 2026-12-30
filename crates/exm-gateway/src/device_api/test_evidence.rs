//! 仅从夹具自己创建的临时目录核对落盘事实，不为 Gateway 开放 Core 内部账本接口。
#[cfg(unix)]
use exm_core::device::DeviceAuditEvent;
use std::{collections::BTreeSet, fs, io::Read, path::Path};

fn read(root: &Path, collection: &str, name: &str, limit: u64) -> Vec<u8> {
    let data = root.join("data");
    let dir = data.join(collection);
    for path in [root, &data, &dir] {
        assert!(fs::symlink_metadata(path).unwrap().is_dir());
    }
    let path = dir.join(name);
    assert!(fs::symlink_metadata(&path).unwrap().is_file());
    let mut bytes = Vec::new();
    fs::File::open(path)
        .unwrap()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .unwrap();
    assert!(bytes.len() as u64 <= limit);
    bytes
}

pub(crate) fn pending(root: &Path) -> BTreeSet<String> {
    let bytes = read(root, "device_admission", "active.json", 128 * 1024);
    let rows: Vec<String> = serde_json::from_slice(&bytes).unwrap();
    assert!(rows.len() <= 256);
    assert!(rows
        .iter()
        .all(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control)));
    let count = rows.len();
    let ids: BTreeSet<_> = rows.into_iter().collect();
    assert_eq!(ids.len(), count);
    ids
}

#[cfg(unix)]
pub(crate) fn audits(root: &Path) -> Vec<DeviceAuditEvent> {
    let bytes = read(root, "device_audit", "events.jsonl", 16 * 1024 * 1024);
    assert_eq!(bytes.last(), Some(&b'\n'), "设备审计缺失或末行未完成");
    std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[cfg(unix)]
pub(crate) fn assert_no_usage(root: &Path) {
    // 夹具没有任何模型请求；坏行、半行或其他会话的用量也不能被算作零。
    let data = root.join("data");
    assert!(fs::symlink_metadata(&data).unwrap().is_dir());
    let usage = data.join("usage");
    match fs::symlink_metadata(&usage) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        result => assert!(result.unwrap().is_dir()),
    }
    for entry in fs::read_dir(usage).unwrap() {
        let meta = entry.unwrap().metadata().unwrap();
        assert!(meta.is_file() && meta.len() == 0);
    }
}
