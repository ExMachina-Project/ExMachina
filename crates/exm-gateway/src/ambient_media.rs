//! 旁听媒体滚动窗口（ambient-media）：群聊里未 @ 的图片/语音先落窗口，
//! 用户随后 @ 提问时把窗口内的媒体并入本轮多模态注入。
//!
//! 背景（部署实测缺陷）：「仅 @ 回复」模式下，未 @ 的纯图消息走旁听路径
//! （imctx: 占位文本），不下载不注入；用户紧接着 @ 机器人问「这是什么」，
//! 本轮拿到的只有占位符——图片语义整个丢失。窗口把「先发图、后 @ 问」
//! 这一高频序列接通：旁听媒体落窗口（带 TTL），@ 轮次取走并入注入。
//!
//! 容量语义：每个冻结流/会话/私域一个窗口，最多 4 条、10 分钟过期；
//! 超限丢最旧。内存态即可——进程重启丢窗口只影响刚发图的旁听，无一致性风险。

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// 只由已冻结输入构造；窗口的路径不是后来绑定会话的材料读取授权。
pub(crate) struct Scope {
    key: String,
    current: crate::platform::ReplySendGuard,
}

impl Scope {
    pub(crate) fn new(key: String, current: crate::platform::ReplySendGuard) -> Self {
        Self {
            key: format!("{:x}", Sha256::digest(key.as_bytes())),
            current,
        }
    }
}

/// 窗口条目：已下载落盘的媒体（kind, 绝对路径, 文件名）——与
/// `stage_inbound_media` 入参同构，@ 轮次直接复用注入链。
#[derive(Debug, Clone)]
pub struct AmbientMedia {
    pub kind: String,
    pub path: String,
    pub name: String,
    pub at_ms: u64,
}

#[derive(Default)]
struct Window {
    items: Vec<AmbientMedia>,
}

/// std Mutex 统一解药（parking_lot 之外的 std::sync::Mutex 毒化兜底）
fn lock_std<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn windows() -> &'static std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<Window>>>> {
    static W: OnceLock<std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<Window>>>>> =
        OnceLock::new();
    W.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

const MAX_WINDOWS: usize = 256;

/// 只回收确实过期且无人持有的窗口；满额拒绝新窗，不挤掉其他私域的活跃材料。
fn admit_window(
    map: &mut HashMap<String, Arc<std::sync::Mutex<Window>>>,
    key: &str,
    now: u64,
) -> Option<Arc<std::sync::Mutex<Window>>> {
    map.retain(|_, window| {
        let mut saved = lock_std(window);
        saved
            .items
            .retain(|item| now.saturating_sub(item.at_ms) < TTL_MS);
        !saved.items.is_empty() || Arc::strong_count(window) > 1
    });
    if let Some(window) = map.get(key) {
        return Some(window.clone());
    }
    if map.len() >= MAX_WINDOWS {
        return None;
    }
    let window = Arc::new(std::sync::Mutex::new(Window::default()));
    map.insert(key.to_owned(), window.clone());
    Some(window)
}

/// 每流窗口上限（条数）与 TTL（ms）
const MAX_ITEMS: usize = 4;
const TTL_MS: u64 = 10 * 60 * 1000;

/// 旁听媒体入窗（已下载落盘的条目；纯文本旁听不进这里）。
/// 顺手做过期清理与容量裁剪（丢最旧）。
pub(crate) fn push(scope: &Scope, items: Vec<(String, String, String)>) {
    if items.is_empty() || !(scope.current)() {
        return;
    }
    let now = exm_core::types::now_ms();
    let Some(win) = admit_window(&mut lock_std(windows()), &scope.key, now) else {
        return;
    };
    let mut w = lock_std(&win);
    if !(scope.current)() {
        return;
    }
    w.items.retain(|m| now.saturating_sub(m.at_ms) < TTL_MS);
    for (kind, path, name) in items {
        w.items.push(AmbientMedia {
            kind,
            path,
            name,
            at_ms: now,
        });
    }
    if w.items.len() > MAX_ITEMS {
        let drain = w.items.len() - MAX_ITEMS;
        w.items.drain(0..drain);
    }
}

/// @ 轮次取走窗口全部媒体（取走即清——只并入触发轮次一次）。
/// 返回条目与 `stage_inbound_media` 的 saved 参数同构。
pub(crate) fn take(scope: &Scope) -> Vec<(String, String, String)> {
    if !(scope.current)() {
        return Vec::new();
    }
    let win = {
        let map = lock_std(windows());
        map.get(&scope.key).cloned()
    };
    let Some(win) = win else {
        return Vec::new();
    };
    let mut w = lock_std(&win);
    if !(scope.current)() {
        return Vec::new();
    }
    let now = exm_core::types::now_ms();
    w.items.retain(|m| now.saturating_sub(m.at_ms) < TTL_MS);
    w.items
        .drain(..)
        .map(|m| (m.kind, m.path, m.name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(ch: &str, chat: &str) -> Scope {
        Scope::new(
            serde_json::to_string(&(ch, chat)).unwrap(),
            Arc::new(|| true),
        )
    }

    /// 入窗 → 取走即清；每流窗口互相隔离
    #[test]
    fn 旁听窗口_入窗取走与流隔离() {
        let first = scope("ch1", "g1");
        let second = scope("ch1", "g2");
        push(
            &first,
            vec![("image".into(), "/tmp/a.png".into(), "a.png".into())],
        );
        push(
            &second,
            vec![("image".into(), "/tmp/b.png".into(), "b.png".into())],
        );
        let g1 = take(&first);
        assert_eq!(g1.len(), 1, "ch1:g1 应有一条");
        assert_eq!(g1[0].1, "/tmp/a.png");
        assert!(take(&first).is_empty(), "取走即清");
        let g2 = take(&second);
        assert_eq!(g2.len(), 1, "其他流窗口不受影响");
    }

    /// 容量上限：超限丢最旧
    #[test]
    fn 旁听窗口_容量上限丢最旧() {
        let key = scope("cap", "g");
        for i in 0..6 {
            push(
                &key,
                vec![("image".into(), format!("/tmp/{i}.png"), format!("{i}.png"))],
            );
        }
        let items = take(&key);
        assert_eq!(items.len(), MAX_ITEMS, "超限裁到上限");
        assert_eq!(items[0].2, "2.png", "最旧两条被丢弃");
    }

    #[test]
    fn 失权窗口不入窗或取窗_作用域键不拼接歧义() {
        let id = uuid::Uuid::new_v4().to_string();
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let checked = live.clone();
        let first = Scope::new(
            serde_json::to_string(&(&id, "a:b", "c")).unwrap(),
            Arc::new(move || checked.load(std::sync::atomic::Ordering::Acquire)),
        );
        let second = Scope::new(
            serde_json::to_string(&(&id, "a", "b:c")).unwrap(),
            Arc::new(|| true),
        );
        push(
            &first,
            vec![(
                "image".into(),
                "/old/private.png".into(),
                "original.png".into(),
            )],
        );
        assert!(take(&second).is_empty());
        live.store(false, std::sync::atomic::Ordering::Release);
        push(
            &first,
            vec![(
                "image".into(),
                "/not/admitted.png".into(),
                "late.png".into(),
            )],
        );
        assert!(take(&first).is_empty());
        // 只检查本来已存的条目没有被旧消费者取走，也没有加入迟到材料。
        let retained = lock_std(windows()).get(&first.key).cloned().unwrap();
        assert_eq!(lock_std(&retained).items.len(), 1);
    }

    #[test]
    fn 私域窗口总量有界_不驱逐活跃材料_只回收已过期且无消费者的窗() {
        let mut map = HashMap::new();
        for index in 0..MAX_WINDOWS {
            let window = admit_window(&mut map, &index.to_string(), 0).unwrap();
            lock_std(&window).items.push(AmbientMedia {
                kind: "image".into(),
                path: "/original/private.png".into(),
                name: "private.png".into(),
                at_ms: 0,
            });
        }
        assert!(admit_window(&mut map, "too-many", 0).is_none());
        assert_eq!(map.len(), MAX_WINDOWS);
        let held = map.get("0").unwrap().clone();
        assert!(admit_window(&mut map, "new-after-expiry", TTL_MS + 1).is_some());
        assert!(
            map.contains_key("0"),
            "尚有消费者持有的窗不能与新producer分裂"
        );
        assert!(lock_std(&held).items.is_empty(), "过期材料仍须丢弃");
        drop(held);
        assert!(admit_window(&mut map, "next", TTL_MS + 1).is_some());
        assert!(!map.contains_key("0"));
    }
}
