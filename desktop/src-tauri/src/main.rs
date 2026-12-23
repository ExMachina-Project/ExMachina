//! EXMACHINA 桌面端（Tauri v2 壳）—— 桌面集成（组 11）
//!
//! 桌面优先形态：**主窗口 = 独立 React 编程工作区**（desktop/src → desktop/dist，经 frontendDist 嵌入二进制），
//! 参考常见 agent 桌面客户端：打开即对话，会话列表 + 流式回答 + 审批内联裁决。
//! 壳拉起捆绑的 exm-gateway 作为后端（REST/WS 同端口），全部管理能力（模型/组/通道/定时/
//! 安全）由工作区设置视图直连环口 API 完成；亦支持 `--remote <url>`。
//! 移动端使用独立应用连接实例后端；浏览器打开网关地址进入 WebUI 管理台。
//!
//! 启动形态：
//! - `exmachina-desktop`                                          —— 拉起捆绑网关，主窗口进入对话界面
//! - `exmachina-desktop --remote http://host:4173 --key <authKey>` —— 直连远程网关
//!
//! 网关地址与密钥经 Tauri 初始化脚本注入 `window.__EXM_GATEWAY__`，对话 UI 据此直连环口。
//!
//! 组 11 桌面集成：
//! - 系统托盘（11.1）：常驻托盘菜单（打开控制面板 / 显示隐藏 / 退出）；关窗默认驻留（可配置完全退出）；
//!   退出级联终止网关子进程
//! - 原生通知（11.2）：壳内 WS 事件流 → 审批 / 定时推送 / 任务完成三类通知（类别开关，desktop.rs 映射单测）
//! - 全局快捷键（11.3）：默认唤起/收起主窗口（可经 desktop.json 或 setDesktopConfig 命令改绑，冲突提示）
//! - 捆绑网关健康监控（6.3）：子进程退出检测 + 一键重启（复用原端口）+ UI 状态层
//! - 版本比对（6.2）：壳注入版本（CARGO_PKG_VERSION），UI 启动 + 6h 周期比对 /api/version

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod desktop;

use desktop::{launch_gateway_authenticated, wait_gateway_ready};
use std::net::TcpListener;
use std::process::Child;
use std::sync::Mutex;
use std::time::Duration;
use tauri::Manager;
use tauri_plugin_notification::NotificationExt;

/// 应用状态：随应用存活的网关子进程（退出时终止）+ 网关地址与密钥（事件桥 / 深链定位用）
struct GatewayChild(Mutex<Option<Child>>);
struct LocalGatewayInfo(Mutex<Option<GatewayInfo>>);
// 原生事件桥只由显式项目选择绑定；不与本地进程的所有权/启动地址混用。
struct ActiveGatewayInfo(Mutex<desktop::EventBridgeState<GatewayInfo>>);
struct TrayMenuItems {
    workspace: tauri::menu::MenuItem<tauri::Wry>,
    approvals: tauri::menu::MenuItem<tauri::Wry>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct GatewayInfo {
    /// 网关基址（http://host:port）
    url: String,
    /// 访问密钥（事件桥 WS 鉴权；远程模式来自 --key）
    key: String,
    /// 此连接是否为远程；本机进程监控由 LocalGatewayInfo 独立归属。
    remote: bool,
    console_url: String,
    lan_enabled: bool,
    lan_url: Option<String>,
    workspace: Option<String>,
}

fn main() {
    // 命令行解析：--remote <url>（远程模式）；--key <authKey>（访问密钥，可选）
    let mut remote: Option<String> = None;
    let mut key: Option<String> = None;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--remote" => remote = args.get(i + 1).cloned(),
            "--key" => key = args.get(i + 1).cloned(),
            _ => {}
        }
        i += 2;
    }

    tauri::Builder::default()
        .manage(GatewayChild(Mutex::new(None)))
        .manage(LocalGatewayInfo(Mutex::new(None)))
        .manage(ActiveGatewayInfo(Mutex::new(desktop::EventBridgeState::default())))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    // 全局快捷键：唤起 / 收起主窗口（按下沿触发，避免重复切换）
                    use tauri_plugin_global_shortcut::ShortcutState;
                    if event.state() == ShortcutState::Pressed {
                        toggle_main_window(app);
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            get_desktop_config,
            set_desktop_config,
            min_window,
            max_window,
            close_window,
            hide_window,
            toggle_max_window,
            gateway_restart,
            get_local_gateway,
            set_event_gateway,
            clear_event_gateway,
            open_console
        ])
        .setup(move |app| {
            let remote_mode = remote.is_some();
            let info = match remote {
                Some(r) => GatewayInfo { url: r.trim_end_matches('/').to_string(), key: key.clone().unwrap_or_default(), remote: true, console_url: r.trim_end_matches('/').to_string(), lan_enabled: false, lan_url: None, workspace: None },
                None => spawn_local_gateway(app.handle(), desktop::DesktopConfig::load().allow_lan)?,
            };
            let url = info.url;
            let key_val = info.key;

            // 主界面：独立 React 编程工作区（desktop/dist，经 frontendDist 打进二进制），
            // 网关只做后端（REST/WS）。网关地址与密钥经初始化脚本注入（window.__EXM_GATEWAY__），
            // UI 据此直连环口；管理组件仅在工作区设置中打开。
            let script = format!(
                "window.__EXM_GATEWAY__ = {{ url: {url}, key: {key}, version: {version}, remote: {remote} }};",
                url = serde_json::to_string(&url)?,
                key = serde_json::to_string(&key_val)?,
                version = serde_json::to_string(env!("CARGO_PKG_VERSION"))?,
                remote = remote_mode,
            );
            tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App("index.html".into()))
                .title("EXMACHINA · 多智能体系统")
                .decorations(false)
                .inner_size(1320.0, 860.0)
                .min_inner_size(420.0, 360.0)
                .initialization_script(&script)
                .build()?;

            // 系统托盘（11.1）：常驻菜单 + 显隐 + 退出（退出级联终止网关子进程）
            build_tray(app.handle())?;
            update_tray_visuals(app.handle());

            // 全局快捷键（11.3）：注册失败（冲突/被占用）→ 提示并引导改绑
            register_shortcut(app.handle(), &desktop::DesktopConfig::load().shortcut);

            // 原生通知事件桥（11.2）：WS 事件流 → 三类通知（类别开关见 desktop.json）
            spawn_event_bridge(app.handle().clone());

            // 捆绑网关健康监控（6.3）：本机模式检测子进程退出 → 事件推 UI（状态显示 +
            // 一键重启）；远程模式不监控进程（只看 UI 侧 WS 连通，退避重连已有）
            if !remote_mode {
                spawn_gateway_monitor(app.handle().clone());
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("Tauri 启动失败")
        .run(|app, event| match event {
            // 关窗驻留（11.1）：默认隐藏并驻留托盘，网关进程持续运行；完全退出行为可配置
            tauri::RunEvent::WindowEvent { label, event: tauri::WindowEvent::CloseRequested { api, .. }, .. } if label == "main" => {
                let cfg = desktop::DesktopConfig::load();
                if !cfg.exit_on_close {
                    if let Some(w) = app.get_webview_window("main") {
                        let _ = w.hide();
                    }
                    api.prevent_close();
                }
            }
            tauri::RunEvent::WindowEvent { label, event: tauri::WindowEvent::Focused(true), .. } if label == "main" => {
                handle_main_window_focus(app, true);
            }
            tauri::RunEvent::WindowEvent { label, event: tauri::WindowEvent::Focused(false), .. } if label == "main" => {
                handle_main_window_focus(app, false);
            }
            // 退出即终止网关子进程（托盘退出 / 完全退出共用此收口）
            tauri::RunEvent::Exit => {
                if let Some(child) = app.state::<GatewayChild>().0.lock().unwrap().as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            _ => {}
        });
}

// ---------------------------------------------------------------- 系统托盘（11.1）

fn build_tray(app: &tauri::AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    let counts = desktop::TrayCounts::default();
    let labels = desktop::tray_menu_labels(&counts);
    let open = MenuItem::with_id(app, "open", &labels.workspace, true, None::<&str>)?;
    let approvals = MenuItem::with_id(app, "approvals", &labels.approvals, true, None::<&str>)?;
    let console = MenuItem::with_id(app, "console", "打开实例控制台", true, None::<&str>)?;
    let toggle = MenuItem::with_id(app, "toggle", "显示 / 隐藏窗口", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&open, &approvals, &console, &separator, &toggle, &quit])?;

    let mut builder = tauri::tray::TrayIconBuilder::with_id("main-tray")
        .menu(&menu)
        .tooltip(&labels.tooltip)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => navigate_main_window(app, false),
            "approvals" => navigate_main_window(app, true),
            "console" => {
                let active = app.state::<ActiveGatewayInfo>();
                let scope = active.0.lock().ok().and_then(|bridge| bridge.current_scope());
                if let Some(scope) = scope {
                    if let Err(error) = open_console(scope.gateway.url) {
                        eprintln!("[desktop] 打开实例控制台失败: {error}");
                    }
                }
            }
            "toggle" => toggle_main_window(app),
            "quit" => {
                // 托盘退出：级联终止网关子进程（RunEvent::Exit 收口）
                app.exit(0);
            }
            _ => {}
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    app.manage(TrayMenuItems { workspace: open, approvals });
    Ok(())
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
    clear_tray_unread(app);
}

fn navigate_main_window(app: &tauri::AppHandle, approvals: bool) {
    show_main_window(app);
    if let Some(window) = app.get_webview_window("main") {
        if let Err(error) = window.eval(desktop::tray_navigation_script(approvals)) {
            eprintln!("[desktop] 托盘导航失败: {error}");
        }
    }
}

fn navigate_main_window_for_scope(app: &tauri::AppHandle, revision: u64) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = handle.state::<ActiveGatewayInfo>();
        let Ok(mut bridge) = state.0.lock() else { return };
        if !bridge.is_current(revision) { return; }
        bridge.clear_unread();
        drop(bridge); // 聚焦事件可能回调计数处理；调用窗口 API 前释放范围锁。
        if let Some(window) = handle.get_webview_window("main") {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
            let _ = with_event_scope(&handle, revision, |_, _| {
                if let Err(error) = window.eval(desktop::tray_navigation_script(true)) {
                    eprintln!("[desktop] 审批通知导航失败: {error}");
                }
            });
        }
        update_tray_visuals(&handle);
    });
}

fn toggle_main_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let visible = w.is_visible().unwrap_or(false);
        let focused = w.is_focused().unwrap_or(false);
        if visible && focused {
            let _ = w.hide();
        } else {
            show_main_window(app);
        }
    }
}

fn clear_tray_unread(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<ActiveGatewayInfo>() {
        if let Ok(mut bridge) = state.0.lock() {
            bridge.clear_unread();
        }
        update_tray_visuals(app);
    }
}

fn handle_main_window_focus(app: &tauri::AppHandle, focused: bool) {
    if let Some(state) = app.try_state::<ActiveGatewayInfo>() {
        if let Ok(mut bridge) = state.0.lock() {
            bridge.on_window_focus(focused);
        }
    }
    update_tray_visuals(app);
}

fn with_event_scope<R>(app: &tauri::AppHandle, revision: u64, update: impl FnOnce(&mut desktop::TrayCounts, &mut bool) -> R) -> Option<R> {
    let state = app.try_state::<ActiveGatewayInfo>()?;
    let mut bridge = state.0.lock().ok()?;
    bridge.apply(revision, update)
}

fn current_event_scope(app: &tauri::AppHandle) -> Option<desktop::EventGatewayScope<GatewayInfo>> {
    let state = app.try_state::<ActiveGatewayInfo>()?;
    let bridge = state.0.lock().ok()?;
    bridge.current_scope()
}

fn disconnect_event_scope(app: &tauri::AppHandle, revision: u64) {
    let background = main_window_in_background(app);
    if with_event_scope(app, revision, |counts, connected| {
        *connected = false;
        counts.on_stream_disconnect_in_background(background);
    }).is_some() { update_tray_visuals(app); }
}

fn local_event_scope(app: &tauri::AppHandle, local: &GatewayInfo) -> Option<u64> {
    current_event_scope(app).filter(|scope| is_owned_local_gateway(&scope.gateway, local)).map(|scope| scope.revision)
}

fn is_owned_local_gateway(active: &GatewayInfo, local: &GatewayInfo) -> bool {
    !active.remote && !local.remote && active.url == local.url && active.key == local.key
}

fn interrupt_local_event_scope(app: &tauri::AppHandle, revision: u64) -> Option<u64> {
    let background = main_window_in_background(app);
    let state = app.state::<ActiveGatewayInfo>();
    let next = match state.0.lock() {
        Ok(mut bridge) => match bridge.interrupt(revision, background) {
            Ok(true) => bridge.current_scope().map(|scope| scope.revision),
            Ok(false) => None,
            Err(error) => { eprintln!("[desktop] {error}"); None },
        },
        Err(_) => None,
    };
    update_tray_visuals(app);
    next
}

fn main_window_in_background(app: &tauri::AppHandle) -> bool {
    app.get_webview_window("main")
        .map(|window| {
            !window.is_visible().unwrap_or(false) || !window.is_focused().unwrap_or(false)
        })
        .unwrap_or(true)
}

fn update_tray_visuals(app: &tauri::AppHandle) {
    let handle = app.clone();
    // 先切主线程再取锁，避免后台持有范围锁等待 UI，而 UI 的 IPC 又等待范围锁。
    let _ = app.run_on_main_thread(move || {
        let state = handle.state::<ActiveGatewayInfo>();
        let Ok(bridge) = state.0.lock() else { return };
        let counts = bridge.counts();
        let labels = desktop::tray_menu_labels(counts);
        if let Some(menu) = handle.try_state::<TrayMenuItems>() {
            let _ = menu.workspace.set_text(labels.workspace);
            let _ = menu.approvals.set_text(labels.approvals);
        }
        if let Some(tray) = handle.tray_by_id("main-tray") {
            let _ = tray.set_tooltip(Some(labels.tooltip));
            #[cfg(target_os = "windows")]
            if let Some(icon) = handle.default_window_icon() {
                let count = counts.badge_count().unwrap_or(0);
                let _ = tray.set_icon(Some(desktop::render_tray_badge(icon, count)));
            }
        }
    });
}

// ---------------------------------------------------------------- 全局快捷键（11.3）

/// 注册全局快捷键；冲突 / 被占用 → 原生通知提示并引导改绑（desktop.json 或 setDesktopConfig 命令）
fn register_shortcut(app: &tauri::AppHandle, combo: &str) {
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};
    let parsed: Shortcut = match combo.parse() {
        Ok(s) => s,
        Err(_) => {
            eprintln!("[desktop] 快捷键不可解析: {combo}");
            return;
        }
    };
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    if let Err(e) = gs.register(parsed) {
        eprintln!("[desktop] 快捷键注册失败（可能被其他应用占用）: {combo}: {e}");
        let _ = app
            .notification()
            .builder()
            .title("全局快捷键注册失败")
            .body(format!("组合键 {combo} 被占用，请在 desktop.json 中改绑 shortcut 字段"))
            .show();
    }
}

/// 读桌面配置（前端设置 / 诊断用）
#[tauri::command]
fn get_desktop_config() -> desktop::DesktopConfig {
    desktop::DesktopConfig::load()
}

// 自绘标题栏的窗口控制按钮（decorations=false，零 ACL 依赖走自有命令）
#[tauri::command]
fn min_window(w: tauri::Window) {
    let _ = w.minimize();
}

#[tauri::command]
fn max_window(w: tauri::Window) {
    if w.is_maximized().unwrap_or(false) {
        let _ = w.unmaximize();
    } else {
        let _ = w.maximize();
    }
}

#[tauri::command]
fn close_window(w: tauri::Window) {
    // 走 CloseRequested 事件：默认隐藏驻留托盘（exit_on_close 时真退出）
    let _ = w.close();
}

#[tauri::command]
fn hide_window(w: tauri::Window) {
    let _ = w.hide();
}

#[tauri::command]
fn toggle_max_window(w: tauri::Window) -> bool {
    let maximized = w.is_maximized().unwrap_or(false);
    if maximized {
        let _ = w.unmaximize();
    } else {
        let _ = w.maximize();
    }
    !maximized
}

/// 保存桌面配置：快捷键改绑即时重注册；冲突返回提示（不落盘失败配置的快捷键行为）
#[tauri::command]
fn set_desktop_config(
    app: tauri::AppHandle,
    exit_on_close: Option<bool>,
    shortcut: Option<String>,
    notify_approval: Option<bool>,
    notify_cron: Option<bool>,
    notify_task_done: Option<bool>,
    allow_lan: Option<bool>,
) -> Result<desktop::DesktopConfig, String> {
    let mut cfg = desktop::DesktopConfig::load();
    if let Some(v) = exit_on_close {
        cfg.exit_on_close = v;
    }
    if let Some(v) = notify_approval {
        cfg.notify_approval = v;
    }
    if let Some(v) = notify_cron {
        cfg.notify_cron = v;
    }
    if let Some(v) = notify_task_done {
        cfg.notify_task_done = v;
    }
    if let Some(v) = allow_lan {
        cfg.allow_lan = v;
    }
    if let Some(s) = shortcut {
        let s = s.trim().to_string();
        if !s.is_empty() {
            use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};
            let parsed: Shortcut = s.parse().map_err(|_| format!("快捷键不可解析: {s}"))?;
            let gs = app.global_shortcut();
            let _ = gs.unregister_all();
            gs.register(parsed).map_err(|_e| {
                // 冲突：恢复旧键注册并提示（不静默吞掉失败）
                let restored: Result<tauri_plugin_global_shortcut::Shortcut, _> =
                    desktop::DesktopConfig::load().shortcut.parse();
                let _ = gs.register(restored.unwrap_or_else(|_| "Alt+Shift+E".parse().unwrap()));
                format!("组合键 {s} 被其他应用占用，请改绑")
            })?;
            cfg.shortcut = s;
        }
    }
    cfg.save()?;
    Ok(cfg)
}

// ---------------------------------------------------------------- 原生通知事件桥（11.2）

/// WS 事件桥线程：订阅网关事件流，审批 / 定时推送 / 任务完成映射为系统原生通知
/// （desktop::map_event 纯函数映射，含类别开关与单测覆盖）。审批通知触发时聚焦主窗口。
fn spawn_event_bridge(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("[desktop] 事件桥启动失败: {e}");
                return;
            }
        };
        rt.block_on(async move {
            loop {
                let Some(scope) = current_event_scope(&app) else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let info = &scope.gateway;
                let ws_url = event_stream_url(&info.url, &info.key, info.workspace.as_deref());
                match connect_and_pump(&app, &ws_url, &scope).await {
                    Ok(()) => return,
                    Err(e) => {
                        if e != "active gateway changed" {
                            disconnect_event_scope(&app, scope.revision);
                        }
                        // 不记录含 key 的连接错误地址；切换范围不必等待旧范围的五秒退避。
                        let changed = with_event_scope(&app, scope.revision, |_, _| ()).is_none();
                        let delay = if changed { Duration::from_millis(100) } else { Duration::from_secs(5) };
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        });
    });
}

async fn connect_and_pump(app: &tauri::AppHandle, ws_url: &str, expected: &desktop::EventGatewayScope<GatewayInfo>) -> Result<(), String> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let (mut ws, _resp) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(ws_url))
        .await.map_err(|_| "事件流连接超时".to_owned())?
        .map_err(|_| "事件流连接失败".to_owned())?;
    with_event_scope(app, expected.revision, |counts, connected| {
        counts.begin_pending_refresh();
        *connected = true;
    }).ok_or("active gateway changed")?;
    update_tray_visuals(app);
    let refresh_app = app.clone();
    let refresh_info = expected.clone();
    tauri::async_runtime::spawn(async move {
        refresh_pending_approvals(refresh_app, refresh_info).await;
    });
    let mut check = tokio::time::interval(Duration::from_secs(2));
    let mut approval_refresh = tokio::time::interval(Duration::from_secs(30));
    approval_refresh.tick().await;
    loop {
        tokio::select! {
            _ = check.tick() => {
                with_event_scope(app, expected.revision, |_, _| ()).ok_or("active gateway changed")?;
            }
            _ = approval_refresh.tick() => {
                let refresh_app = app.clone();
                let refresh_info = expected.clone();
                tauri::async_runtime::spawn(async move {
                    refresh_pending_approvals(refresh_app, refresh_info).await;
                });
            }
            msg = ws.next() => match msg {
            Some(msg) => match msg {
            Ok(Message::Text(text)) => {
                let Ok(evt) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                let kind = evt.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let cfg = desktop::DesktopConfig::load();
                let payload = evt.get("payload").cloned().unwrap_or(serde_json::Value::Null);
                let background = main_window_in_background(app);
                let changed = with_event_scope(app, expected.revision, |counts, _| counts.record_event(kind, &payload, background))
                    .ok_or("active gateway changed")?;
                if changed {
                    update_tray_visuals(app);
                }
                if matches!(kind, "approval.required" | "approval.resolved") {
                    let refresh_app = app.clone();
                    let refresh_info = expected.clone();
                    tauri::async_runtime::spawn(async move {
                        refresh_pending_approvals(refresh_app, refresh_info).await;
                    });
                }
                if let Some(n) = desktop::map_event(kind, &payload, &cfg) {
                    let notify_app = app.clone();
                    let revision = expected.revision;
                    let approval = n.category == "approval";
                    let _ = app.run_on_main_thread(move || {
                        let delivered = with_event_scope(&notify_app, revision, |_, _| {
                            let _ = notify_app.notification().builder().title(n.title).body(n.body).show();
                        }).is_some();
                        if delivered && approval { navigate_main_window_for_scope(&notify_app, revision); }
                    });
                }
            }
            Ok(Message::Ping(_)) => {
                // Tungstenite queues Pong while reading; flush it even when no events arrive.
                ws.flush().await.map_err(|e| e.to_string())?;
            }
            Ok(Message::Close(_)) | Err(_) => return Err("事件流已关闭".into()),
            _ => {}
            },
            None => return Err("事件流已结束".into()),
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct PendingApprovalSnapshotEntry {
    id: String,
}

async fn refresh_pending_approvals(app: tauri::AppHandle, expected: desktop::EventGatewayScope<GatewayInfo>) {
    let refresh = with_event_scope(&app, expected.revision, |counts, connected| {
        (*connected).then(|| counts.start_approval_refresh())
    }).flatten();
    let Some((approval_revision, snapshot_revision)) = refresh else { return };
    update_tray_visuals(&app);

    let result = async {
        let info = &expected.gateway;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| "无法创建审批计数请求".to_owned())?;
        let endpoint = format!("{}/api/approvals", info.url.trim_end_matches('/'));
        let mut request = client
            .get(endpoint)
            .query(&[("status", "pending"), ("limit", "1000")]);
        if !info.key.is_empty() {
            request = request.header("X-Auth-Key", &info.key);
        }
        if let Some(workspace) = info.workspace.as_deref() {
            let encoded_workspace = percent_encode_query_value(workspace);
            request = request
                .header("X-Exm-Workspace", encoded_workspace)
                .query(&[("workspace", workspace)]);
        }
        let response = request
            .send()
            .await
            .map_err(|_| "审批计数暂不可用".to_owned())?
            .error_for_status()
            .map_err(|_| "审批计数暂不可用".to_owned())?;
        let items = response
            .json::<Vec<PendingApprovalSnapshotEntry>>()
            .await
            .map_err(|_| "审批计数响应无效".to_owned())?;
        Ok::<_, String>(items.into_iter().map(|item| item.id).collect::<Vec<_>>())
    }
    .await;

    if with_event_scope(&app, expected.revision, |counts, connected| match result {
        Ok(ids) if *connected => counts.finish_approval_refresh(ids, approval_revision, snapshot_revision),
        Err(_) if *connected => counts.fail_approval_refresh(approval_revision, snapshot_revision),
        _ => false,
    }).is_some() { update_tray_visuals(&app); }
}

/// Keep reverse-proxy path prefixes, and append authentication after the WS path.
fn event_stream_url(base: &str, key: &str, workspace: Option<&str>) -> String {
    let base = base.trim_end_matches('/');
    let base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    let mut params = Vec::new();
    if let Some(workspace) = workspace {
        params.push(format!("workspace={}", percent_encode_query_value(workspace)));
    }
    if !key.is_empty() { params.push(format!("key={}", percent_encode_query_value(key))); }
    if params.is_empty() { format!("{base}/ws") } else { format!("{base}/ws?{}", params.join("&")) }
}

fn percent_encode_query_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

// ---------------------------------------------------------------- 本地网关（捆绑交付）

/// 捆绑网关健康监控（6.3）：轮询子进程退出状态，检测到退出即发 `gateway://down`
/// 事件到主窗口（UI 呈现状态 + 一键重启）。恢复正常（重启成功）发 `gateway://up`。
/// 退出检测后停止轮询（进程已死，重启由用户经 UI 触发 gateway_restart 命令）。
fn spawn_gateway_monitor(app: tauri::AppHandle) {
    let expected_pid = app.state::<GatewayChild>().0.lock().ok().and_then(|child| child.as_ref().map(Child::id));
    let Some(expected_pid) = expected_pid else { return };
    std::thread::spawn(move || loop {
        // 进程监控独立于活动项目；选到远程也不能停止本机子进程的退出检测。
        let local = app.state::<LocalGatewayInfo>().0.lock().ok().and_then(|info| info.clone());
        let scope_revision = local.as_ref().and_then(|info| local_event_scope(&app, info));
        {
            let state = app.state::<GatewayChild>();
            let mut guard = match state.0.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            let Some(child) = guard.as_mut().filter(|child| child.id() == expected_pid) else { return };
            if matches!(child.try_wait(), Ok(Some(_))) {
                // 检测和清槽在同一 child 锁内，旧监控不能误清重启后的新进程。
                *guard = None;
                drop(guard);
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || {
                    let state = handle.state::<GatewayChild>();
                    let Ok(child) = state.0.lock() else { return };
                    // 已完成重启时，旧健康结果不得把新进程 UI 标为 down。
                    if child.is_some() { return; }
                    if let Some(revision) = scope_revision { let _ = interrupt_local_event_scope(&handle, revision); }
                    eprintln!("[desktop] 捆绑网关进程退出，通知 UI（可一键重启）");
                    use tauri::Emitter;
                    if let Some(w) = handle.get_webview_window("main") { let _ = w.emit("gateway://down", ()); }
                });
                return;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    });
}

/// 一键重启捆绑网关（6.3）：复用原端口（UI 与事件桥寻址不变），拉起成功发
/// `gateway://up` 事件并重启健康监控；失败返回错误文案（UI 呈现原因）。
/// 只操作 LocalGatewayInfo 对应的托管进程，不把当前活动远程项目当作本机进程。
#[tauri::command]
fn gateway_restart(app: tauri::AppHandle) -> Result<GatewayInfo, String> {
    // 本地启动/重启互斥。锁序为 local -> child；范围锁从不持有后再取 local/child。
    let local_state = app.state::<LocalGatewayInfo>();
    let mut local = local_state.0.lock().map_err(|e| e.to_string())?;
    let mut info = local.clone().ok_or("尚未启动本机托管实例；远程实例不能由客户端重启")?;
    let restarting_scope = local_event_scope(&app, &info).and_then(|revision| interrupt_local_event_scope(&app, revision));
    {
        let gateway_child = app.state::<GatewayChild>();
        let mut child = gateway_child.0.lock().map_err(|e| e.to_string())?;
        if let Some(mut running) = child.take() {
            if running.try_wait().ok().flatten().is_none() { running.kill().map_err(|e| e.to_string())?; }
            let _ = running.wait();
        }
    }
    // 从本机托管描述提取原端口，不读取活动项目的远程地址或凭据。
    let port = desktop::port_of_url(&info.url).ok_or("无法解析网关端口")?;
    let allow_lan = desktop::DesktopConfig::load().allow_lan;
    match spawn_gateway_on_port(&app, port, &info.key, allow_lan) {
        Ok(p) => {
            info.url = format!("http://127.0.0.1:{p}");
            info.lan_enabled = allow_lan;
            info.lan_url = info.lan_enabled.then(|| lan_address(p)).flatten();
            info.console_url = info.lan_url.clone().unwrap_or_default();
            *local = Some(info.clone());
            // 作废重启窗口内可能连到旧进程的握手；期间选了别的项目则不触碰它。
            if let Some(revision) = restarting_scope { let _ = interrupt_local_event_scope(&app, revision); }
            use tauri::Emitter;
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.emit("gateway://up", info.url.clone());
            }
            spawn_gateway_monitor(app.clone());
            Ok(info)
        }
        Err(e) => Err(format!("网关重启失败：{e}")),
    }
}

/// 拉起捆绑的 exm-gateway：空闲端口 + 独立数据目录，就绪后返回 UI 地址（REST / WS / WebUI 同端口）
fn spawn_local_gateway(app: &tauri::AppHandle, allow_lan: bool) -> Result<GatewayInfo, Box<dyn std::error::Error>> {
    let state = app.state::<LocalGatewayInfo>();
    let mut local = state.0.lock().map_err(|e| e.to_string())?;
    if let Some(info) = local.as_ref() { return Ok(info.clone()); }
    let port = free_port();
    let key = uuid::Uuid::new_v4().to_string();
    spawn_gateway_on_port(app, port, &key, allow_lan)?;
    let lan_url = allow_lan.then(|| lan_address(port)).flatten();
    let console_url = lan_url.clone().unwrap_or_default();
    let info = GatewayInfo { url: format!("http://127.0.0.1:{port}"), key, remote: false, console_url, lan_enabled: allow_lan, lan_url, workspace: None };
    *local = Some(info.clone());
    Ok(info)
}

#[tauri::command]
async fn get_local_gateway(app: tauri::AppHandle) -> Result<GatewayInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let was_started = app.state::<LocalGatewayInfo>().0.lock().map_err(|e| e.to_string())?.is_some();
        let info = spawn_local_gateway(&app, desktop::DesktopConfig::load().allow_lan).map_err(|e| e.to_string())?;
        if !was_started {
            spawn_gateway_monitor(app);
        }
        Ok(info)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
fn set_event_gateway(app: tauri::AppHandle, url: String, key: String, remote: bool, workspace: Option<String>, expected_scope_revision: u64) -> Result<(), String> {
    let parsed = tauri::Url::parse(&url).map_err(|e| e.to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("网关地址仅支持 HTTP(S)".into());
    }
    let active = app.state::<ActiveGatewayInfo>();
    active.0.lock().map_err(|e| e.to_string())?.bind(expected_scope_revision, GatewayInfo {
        url: url.clone(), key, remote, console_url: url, lan_enabled: false, lan_url: None, workspace,
    })?;
    update_tray_visuals(&app);
    Ok(())
}

/// 清空本身换代并返回栅栏。旧 set/WS/审批/健康结果均不能恢复被清空的范围。
#[tauri::command]
fn clear_event_gateway(app: tauri::AppHandle) -> Result<u64, String> {
    let revision = app.state::<ActiveGatewayInfo>().0.lock().map_err(|e| e.to_string())?.clear()?;
    update_tray_visuals(&app);
    Ok(revision)
}

#[tauri::command]
fn open_console(url: String) -> Result<(), String> {
    let parsed = tauri::Url::parse(&url).map_err(|e| e.to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("控制台仅支持 HTTP(S) 地址".into());
    }
    #[cfg(target_os = "windows")]
    let mut command = { let mut cmd = std::process::Command::new("rundll32"); cmd.arg("url.dll,FileProtocolHandler"); cmd };
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");
    command.arg(parsed.as_str()).spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// 在指定端口拉起捆绑网关（首启随机端口 / 重启复用原端口——UI 与事件桥寻址不变）。
/// 就绪语义同首启：TCP 可连即就绪（最多 30s；提前退出立即报错）。
fn spawn_gateway_on_port(
    app: &tauri::AppHandle,
    port: u16,
    key: &str,
    allow_lan: bool,
) -> Result<u16, Box<dyn std::error::Error>> {
    let mut bin_dirs = vec![app.path().resource_dir()?.join("binaries")];
    // `tauri dev`/debug binaries do not always carry the cargo marker that
    // tauri-utils uses to identify a target directory. Keep the production
    // lookup above authoritative, but let an adjacent debug `binaries/` dir
    // work for local Linux/macOS acceptance runs and contributors.
    #[cfg(debug_assertions)]
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            bin_dirs.push(parent.join("binaries"));
        }
    }
    let gateway = bin_dirs
        .into_iter()
        .flat_map(|dir| {
            ["exm-gateway.exe", "exm-gateway"]
                .into_iter()
                .map(move |name| dir.join(name))
        })
        .find(|path| path.is_file())
        .ok_or("未找到捆绑的 exm-gateway（检查 src-tauri/binaries/，见 desktop/README.md）")?;
    let data_dir = desktop::data_dir().join("ExMachina");
    let mut child = launch_gateway_authenticated(&gateway, &data_dir, port, Some(key), if allow_lan { "0.0.0.0" } else { "127.0.0.1" })?;
    wait_gateway_ready(&mut child, port).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    *app.state::<GatewayChild>().0.lock().unwrap() = Some(child);
    Ok(port)
}

fn lan_address(port: u16) -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:80").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback()).then(|| format!("http://{ip}:{port}"))
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(4173)
}

#[cfg(test)]
mod query_encoding_tests {
    use super::{event_stream_url, percent_encode_query_value};

    #[test]
    fn notification_stream_path_precedes_authentication() {
        assert_eq!(
            event_stream_url("http://localhost:4173/", "a&b", None),
            "ws://localhost:4173/ws?key=a%26b"
        );
        assert_eq!(
            event_stream_url("http://localhost:4173/", "k", Some("/tmp/a b")),
            "ws://localhost:4173/ws?workspace=%2Ftmp%2Fa%20b&key=k"
        );
        assert_eq!(
            event_stream_url("https://example.com/agent/", "", None),
            "wss://example.com/agent/ws"
        );
    }

    #[test]
    fn websocket_key_is_encoded_as_a_query_value() {
        assert_eq!(
            percent_encode_query_value("key with+/&中文"),
            "key%20with%2B%2F%26%E4%B8%AD%E6%96%87"
        );
        assert_eq!(percent_encode_query_value("safe-._~"), "safe-._~");
    }
}

#[cfg(test)]
mod bridge_ownership_tests {
    use super::*;

    fn local() -> GatewayInfo {
        GatewayInfo { url: "http://127.0.0.1:4173".into(), key: "synthetic-only".into(), remote: false,
            console_url: "".into(), lan_enabled: false, lan_url: None, workspace: None }
    }

    #[test]
    fn 本机进程归属不由当前项目或同名远程连接替代() {
        let local = local();
        let mut project = local.clone();
        project.workspace = Some("/project/a".into());
        assert!(is_owned_local_gateway(&project, &local));
        project.workspace = Some("/project/b".into());
        assert!(is_owned_local_gateway(&project, &local), "两个本机项目仍共享同一托管进程");
        project.remote = true;
        assert!(!is_owned_local_gateway(&project, &local));
        project.remote = false;
        project.key = "other-synthetic-key".into();
        assert!(!is_owned_local_gateway(&project, &local));
        project.key = local.key.clone();
        project.url = "https://remote.invalid".into();
        assert!(!is_owned_local_gateway(&project, &local));
    }

    #[test]
    fn 迟到本机健康结果不覆盖后来选择的远程桥() {
        let local = local();
        let mut bridge = desktop::EventBridgeState::default();
        let fence = bridge.clear().unwrap();
        let old_local = bridge.bind(fence, local.clone()).unwrap();
        let fence = bridge.clear().unwrap();
        let mut remote = local.clone();
        remote.remote = true;
        let remote_revision = bridge.bind(fence, remote).unwrap();
        assert!(!bridge.interrupt(old_local, true).unwrap());
        assert_eq!(bridge.current_scope().unwrap().revision, remote_revision);
        assert!(bridge.current_scope().unwrap().gateway.remote);
    }

    #[test]
    fn 桥内部代际不混入前端网关连接描述() {
        let value = serde_json::to_value(local()).unwrap();
        let fields = value.as_object().unwrap();
        assert_eq!(fields.len(), 7);
        for key in ["url", "key", "remote", "consoleUrl", "lanEnabled", "lanUrl", "workspace"] {
            assert!(fields.contains_key(key));
        }
        assert!(!fields.contains_key("scopeRevision"));
    }
}
