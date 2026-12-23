//! Browser automation tools backed by the optional headless browser service.

use super::*;

fn wrap_page_result(kind: &str, source: &str, content: &str, max_chars: usize) -> String {
    crate::tools::wrap_external_for(kind, source, content, max_chars)
}

impl ToolGateway {
    /// 浏览器自动化（headless Chrome + CDP）：按任务会话懒启动；同会话串行、跨会话隔离。
    /// 探测不到浏览器时该工具不会出现在下发 schema 里（此处兜底报错）。
    pub(crate) async fn tool_browser(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> ToolResult {
        let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("open");
        if op == "stop" {
            return match self.browser.stop(session_id).await {
                Ok(true) => {
                    ToolResult::ok("已独立停止当前会话的浏览器操作；下次调用将重新观察页面")
                }
                Ok(false) => ToolResult::ok("当前任务会话没有正在运行的浏览器"),
                Err(error) => ToolResult::err(format!("停止浏览器操作失败：{error}")),
            };
        }
        if op == "close" {
            return match self.browser.close(session_id).await {
                Ok(true) => ToolResult::ok("当前任务会话的浏览器已关闭"),
                Ok(false) => ToolResult::ok("当前任务会话的浏览器未启动"),
                Err(error) => ToolResult::err(format!("浏览器已停止，但资源清理失败：{error}")),
            };
        }
        let root = self.workspace_for_session(session_id);
        let (entry, _call_guard) = match self.browser.get_or_create(session_id) {
            Ok(value) => value,
            Err(error) => return ToolResult::err(error.to_string()),
        };
        if entry
            .close_requested
            .load(std::sync::atomic::Ordering::Acquire)
            || entry
                .stop_requested
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return ToolResult::err("浏览器会话正在停止或关闭，请稍后重新观察");
        }
        let mut guard = entry.session.lock().await;
        if entry
            .close_requested
            .load(std::sync::atomic::Ordering::Acquire)
            || entry
                .stop_requested
                .load(std::sync::atomic::Ordering::Acquire)
        {
            if let Some(mut session) = guard.take() {
                let _ = session.shutdown();
            }
            drop(guard);
            return ToolResult::err("浏览器会话已停止或关闭");
        }
        if let Err(error) = entry.discard_disconnected(&mut guard) {
            return ToolResult::err(format!("失效浏览器资源清理失败，拒绝重建上下文：{error}"));
        }
        if entry
            .needs_observation
            .load(std::sync::atomic::Ordering::Acquire)
            && op != "observe"
        {
            return ToolResult::err(
                "浏览器连接曾意外断开；请先显式 op=observe 重新确认页面，再发起后续动作",
            );
        }
        if guard
            .as_ref()
            .is_some_and(|session| !session.belongs_to(&root))
        {
            if let Some(mut previous) = guard.take() {
                if let Err(error) = previous.shutdown() {
                    *guard = Some(previous);
                    return ToolResult::err(format!(
                        "旧工作区浏览器停止/清理失败，拒绝启动新会话：{error}"
                    ));
                }
            }
        }
        if guard.is_none() {
            if entry
                .stop_requested
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return ToolResult::err("浏览器启动期间收到停止请求；请重新观察后重试");
            }
            let launch_policy = crate::browser::BrowserLaunchPolicy {
                allow_network: self.sandbox.allow_network,
                exec_user: self.security.exec_user.clone(),
                exec_home: self.security.exec_home.clone(),
            };
            match crate::browser::BrowserSession::launch_with_policy(
                &self.browser_cfg,
                &root,
                &launch_policy,
            )
            .await
            {
                Ok(session) => {
                    entry.bind_dispatcher(&session);
                    *guard = Some(session);
                }
                Err(error) => {
                    drop(guard);
                    return ToolResult::err(format!("启动浏览器失败：{error}"));
                }
            }
        }
        let session = match guard.as_mut() {
            Some(session) => session,
            None => return ToolResult::err("浏览器会话不可用"),
        };
        if entry
            .stop_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return ToolResult::err("浏览器操作已停止；请重新观察页面后重试");
        }
        let max_default = self.browser_cfg.max_chars;
        let max = args
            .get("maxChars")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(max_default);
        match op {
            "tabs" => match session.list_tabs().await {
                Ok(tabs) => {
                    let url = session.current_url().await.unwrap_or_default();
                    ToolResult::ok(wrap_page_result("网页标签页", &url, &tabs.to_string(), max))
                }
                Err(error) => ToolResult::err(format!("标签页列表失败：{error}")),
            },
            "tab_open" => {
                let url = args
                    .get("url")
                    .and_then(|value| value.as_str())
                    .unwrap_or("about:blank");
                match session.open_tab(url).await {
                    Ok(tab) => {
                        let source = tab
                            .get("url")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or(url);
                        ToolResult::ok(wrap_page_result(
                            "网页标签页",
                            source,
                            &tab.to_string(),
                            max,
                        ))
                    }
                    Err(error) => ToolResult::err(format!("创建标签页失败：{error}")),
                }
            }
            "tab_select" => {
                let tab_id = args
                    .get("tabId")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                match session.select_tab(tab_id).await {
                    Ok(tab) => {
                        let source = tab
                            .get("url")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        ToolResult::ok(wrap_page_result(
                            "网页标签页",
                            source,
                            &tab.to_string(),
                            max,
                        ))
                    }
                    Err(error) => ToolResult::err(format!("选择标签页失败：{error}")),
                }
            }
            "tab_close" => {
                let tab_id = args
                    .get("tabId")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                match session.close_tab(tab_id).await {
                    Ok(result) => ToolResult::ok(result.to_string()),
                    Err(error) => ToolResult::err(format!("关闭标签页失败：{error}")),
                }
            }
            "dialog" => {
                let action = args
                    .get("action")
                    .and_then(|value| value.as_str())
                    .unwrap_or("list");
                let tab_id = args.get("tabId").and_then(|value| value.as_str());
                let prompt_text = args.get("promptText").and_then(|value| value.as_str());
                match session.handle_dialog(action, tab_id, prompt_text).await {
                    Ok(result) => {
                        let url = session.current_url().await.unwrap_or_default();
                        ToolResult::ok(wrap_page_result(
                            "网页对话框",
                            &url,
                            &result.to_string(),
                            max,
                        ))
                    }
                    Err(error) => ToolResult::err(format!("网页对话框处理失败：{error}")),
                }
            }
            "download" => {
                let action = args
                    .get("action")
                    .and_then(|value| value.as_str())
                    .unwrap_or("list");
                let download_id = args.get("downloadId").and_then(|value| value.as_str());
                let filename = args.get("name").and_then(|value| value.as_str());
                let timeout_ms = args
                    .get("timeoutMs")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(5_000);
                if !(1..=30_000).contains(&timeout_ms) {
                    return ToolResult::err("timeoutMs 必须在 1..=30000 范围内");
                }
                match session
                    .download_action(
                        action,
                        download_id,
                        filename,
                        std::time::Duration::from_millis(timeout_ms),
                    )
                    .await
                {
                    Ok(result) => {
                        let url = session.current_url().await.unwrap_or_default();
                        ToolResult::ok(wrap_page_result(
                            "网页下载状态",
                            &url,
                            &result.to_string(),
                            max,
                        ))
                    }
                    Err(error) => ToolResult::err(format!("浏览器下载操作失败：{error}")),
                }
            }
            "upload" => {
                let reference = args
                    .get("ref")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let path = args
                    .get("path")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                match session.upload_file(reference, path).await {
                    Ok(result) => ToolResult::ok(result.to_string()),
                    Err(error) => ToolResult::err(format!("文件上传失败：{error}")),
                }
            }
            "open" => {
                let url = args
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if !(url.starts_with("http://")
                    || url.starts_with("https://")
                    || url.starts_with("file://")
                    || url.starts_with("about:"))
                {
                    return ToolResult::err("url 需以 http(s):// 开头（本地文件用 file://）");
                }
                let final_url = match session.navigate(url).await {
                    Ok(final_url) => final_url,
                    Err(error) => return ToolResult::err(format!("导航失败：{error}")),
                };
                match session.page_text(max).await {
                    Ok((title, text)) => {
                        let content = format!("标题：{title}\nURL：{final_url}\n\n{text}");
                        ToolResult::ok(format!(
                            "已加载网页\n{}",
                            wrap_page_result("网页", &final_url, &content, max)
                        ))
                    }
                    Err(e) => ToolResult::err(format!("读取页面失败：{e}")),
                }
            }
            "text" => match session.page_text(max).await {
                Ok((title, text)) => {
                    let url = session.current_url().await.unwrap_or_default();
                    ToolResult::ok(wrap_page_result(
                        "网页",
                        &url,
                        &format!("标题：{title}\n\n{text}"),
                        max,
                    ))
                }
                Err(e) => ToolResult::err(format!("读取页面失败：{e}")),
            },
            "observe" => match session.observe_page().await {
                Ok(observation) => {
                    entry
                        .needs_observation
                        .store(false, std::sync::atomic::Ordering::Release);
                    let url = session.current_url().await.unwrap_or_default();
                        ToolResult::ok(wrap_page_result(
                            "网页观察",
                            &url,
                            &observation.to_string(),
                            max,
                        ))
                    }
                Err(error) => ToolResult::err(format!("页面观察失败：{error}")),
            },
            "locate" => {
                let optional = |key: &str| args.get(key).and_then(|value| value.as_str());
                match session
                    .locate_element(
                        optional("role"),
                        optional("name"),
                        optional("text"),
                        optional("selector"),
                        optional("frameId"),
                    )
                    .await
                {
                    Ok(element) => {
                        let url = session.current_url().await.unwrap_or_default();
                        ToolResult::ok(wrap_page_result(
                            "网页定位结果",
                            &url,
                            &element.to_string(),
                            max,
                        ))
                    }
                    Err(error) => ToolResult::err(error.to_string()),
                }
            }
            "click" => {
                let reference = args
                    .get("ref")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                if reference.is_empty() {
                    return ToolResult::err("click 需要 observe/locate 返回的 ref");
                }
                match session.click_element(reference).await {
                    Ok(true) => ToolResult::ok(
                        "点击已派发，页面打开了待处理对话框；请用 op=dialog action=list 查看，再显式 accept 或 dismiss",
                    ),
                    Ok(false) => ToolResult::ok("已向唯一、可见且可用的页面元素派发一次点击"),
                    Err(error) => ToolResult::err(format!("点击失败：{error}")),
                }
            }
            "fill" => {
                let reference = args
                    .get("ref")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                if reference.is_empty() {
                    return ToolResult::err("fill 需要 observe/locate 返回的 ref");
                }
                let value = args
                    .get("value")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                match session.fill_element(reference, value).await {
                    Ok(()) => ToolResult::ok("已通过浏览器原生输入替换字段内容，并完成焦点移出"),
                    Err(error) => ToolResult::err(format!("填入失败：{error}")),
                }
            }
            "select" => {
                let reference = args
                    .get("ref")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                if reference.is_empty() {
                    return ToolResult::err("select 需要 observe/locate 返回的 ref");
                }
                let option = args
                    .get("option")
                    .and_then(|value| value.as_str())
                    .or_else(|| args.get("value").and_then(|value| value.as_str()));
                let option_index = args
                    .get("optionIndex")
                    .and_then(|value| value.as_u64())
                    .and_then(|value| usize::try_from(value).ok());
                match session
                    .select_element(reference, option, option_index)
                    .await
                {
                    Ok(result) => ToolResult::ok(result.to_string()),
                    Err(error) => ToolResult::err(format!("选择失败：{error}")),
                }
            }
            "check" => {
                let reference = args
                    .get("ref")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                if reference.is_empty() {
                    return ToolResult::err("check 需要 observe/locate 返回的 ref");
                }
                let checked = args
                    .get("checked")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(true);
                match session.set_checked_element(reference, checked).await {
                    Ok(result) => ToolResult::ok(result.to_string()),
                    Err(error) => ToolResult::err(format!("勾选失败：{error}")),
                }
            }
            "key" => {
                let reference = args
                    .get("ref")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                if reference.is_empty() {
                    return ToolResult::err("key 需要 observe/locate 返回的 ref");
                }
                let key = args
                    .get("key")
                    .and_then(|value| value.as_str())
                    .or_else(|| args.get("combo").and_then(|value| value.as_str()))
                    .unwrap_or("");
                let modifiers = args
                    .get("modifiers")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                match session.key_element(reference, key, modifiers).await {
                    Ok(result) => ToolResult::ok(result.to_string()),
                    Err(error) => ToolResult::err(format!("键盘操作失败：{error}")),
                }
            }
            "scroll" => {
                let reference = args.get("ref").and_then(|value| value.as_str());
                let delta_x = args
                    .get("dx")
                    .and_then(|value| value.as_i64())
                    .unwrap_or(0);
                let delta_y = args
                    .get("dy")
                    .and_then(|value| value.as_i64())
                    .unwrap_or(0);
                match session.scroll_element(reference, delta_x, delta_y).await {
                    Ok(result) => ToolResult::ok(result.to_string()),
                    Err(error) => ToolResult::err(format!("滚动失败：{error}")),
                }
            }
            "wait" => {
                let condition = args
                    .get("condition")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let timeout_ms = args
                    .get("timeoutMs")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(5_000);
                if !(1..=30_000).contains(&timeout_ms) {
                    return ToolResult::err("timeoutMs 必须在 1..=30000 范围内");
                }
                let timeout = std::time::Duration::from_millis(timeout_ms);
                match condition {
                    "url" => {
                        let expected = args
                            .get("expectedUrl")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        match session.wait_for_url(expected, timeout).await {
                            Ok(url) => ToolResult::ok(format!("URL 条件已满足：{url}")),
                            Err(error) => ToolResult::err(error.to_string()),
                        }
                    }
                    "state" => {
                        let state = args
                            .get("state")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        match session.wait_for_ready_state(state, timeout).await {
                            Ok(state) => ToolResult::ok(format!("页面状态已达到：{state}")),
                            Err(error) => ToolResult::err(error.to_string()),
                        }
                    }
                    "selector" => {
                        let selector = args
                            .get("selector")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        match session.wait_for_selector(selector, timeout).await {
                            Ok(()) => ToolResult::ok(format!("页面元素已出现：{selector}")),
                            Err(error) => ToolResult::err(error.to_string()),
                        }
                    }
                    _ => ToolResult::err("wait.condition 必须是 url、state 或 selector"),
                }
            }
            "eval" => {
                let expr = args
                    .get("expression")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if expr.trim().is_empty() {
                    return ToolResult::err("eval 需要 expression");
                }
                match session.eval(expr).await {
                    Ok(v) => {
                        let url = session.current_url().await.unwrap_or_default();
                        ToolResult::ok(wrap_page_result("网页脚本结果", &url, &v, max))
                    }
                    Err(e) => ToolResult::err(format!("脚本执行失败：{e}")),
                }
            }
            "screenshot" => {
                let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
                match session.screenshot(&root, name).await {
                    Ok(rel) => {
                        // 仅登记原会话来源；没有平台读取/上传授权。
                        if self.store.outbox_push(session_id, "image", &rel, "网页截图").is_err() {
                            return ToolResult::err("截图已保存，但原会话耐久来源登记失败；未作为可预览或可交付产物发布，不自动重试");
                        }
                        ToolResult::ok(format!(
                            "截图已保存并登记：{rel}（媒体面板可显式核对真实字节；未自动读取或外发）"
                        ))
                        .with_images(vec![rel])
                    }
                    Err(e) => ToolResult::err(format!("截图失败：{e}")),
                }
            }
            // 浏览器搜索（browser-search）：导航搜索引擎取渲染后结果——
            // 无需 API Key，与 search.* 后端互补（API 给结构化结果，这里给
            // 「真实网页所见」）。结果提取用引擎无关的启发式 JS（h2/h3 结果标题 +
            // 最近 a[href]），够用且不依赖引擎 DOM 结构细节。
            "search" => {
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if query.is_empty() {
                    return ToolResult::err("search 需要 query");
                }
                let engine = self.browser_cfg.search_engine.trim().to_lowercase();
                let url = match engine.as_str() {
                    "duckduckgo" | "ddg" => {
                        format!("https://duckduckgo.com/?q={}", urlencode(query))
                    }
                    "baidu" => format!("https://www.baidu.com/s?wd={}", urlencode(query)),
                    // 缺省 bing（国内可达、结果页无需登录）
                    _ => format!("https://www.bing.com/search?q={}", urlencode(query)),
                };
                if let Err(e) = session.navigate(&url).await {
                    return ToolResult::err(format!("搜索导航失败：{e}"));
                }
                // 结果渲染等待：导航完成 ≠ 结果就绪（Bing/DDG 结果由 JS 异步注入）。
                // 轮询「结果容器的标题」出现（页头导航 h2 不算），最多 ~5s；
                // 超时则尽力提取（启发式兜底会接住）。
                for _ in 0..10 {
                    let ready = session
                        .eval(
                            "document.querySelectorAll('#b_results h2, #b_results h3, \
                             #links .result__title, #content_left h3').length",
                        )
                        .await
                        .ok()
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if ready >= 1 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                // 结果提取：引擎无关启发式——主内容区里的 h2/h3 标题 + 链接 + 摘要。
                // 注意 headless 下 innerText 可能为空（布局未渲染），用 textContent。
                let extract = r#"(function(){
                    var out = [];
                    var seen = {};
                    // Bing/DDG 结果标题多为 h2，百度为 h3；取容器块再找链接与摘要
                    var heads = document.querySelectorAll('#b_results h2, #b_results h3, #links .result__title, #content_left .result h3, #content_left .c-container h3');
                    for (var i = 0; i < heads.length && out.length < 12; i++) {
                        var h = heads[i];
                        var a = h.querySelector('a[href]') || (h.closest('li, .result, .c-container') || document).querySelector('a[href]');
                        if (!a) continue;
                        var href = a.href || '';
                        var title = ((a.textContent || h.textContent || '') + '').trim();
                        if (!href || !title || seen[href + title]) continue;
                        seen[href + title] = 1;
                        // 摘要：标题容器所在块的后续文本
                        var block = h.closest('li, .result, .c-container') || h.parentElement;
                        var text = block ? ((block.textContent || '') + '') : '';
                        // 压掉连续空白与空行
                        text = text.replace(title, '').replace(/\s+\n/g, '\n').replace(/\n{2,}/g, '\n').trim();
                        out.push({ title: title, url: href, snippet: text.slice(0, 200) });
                    }
                    return JSON.stringify(out);
                })()"#;
                let raw = match session.eval(extract).await {
                    Ok(v) => v,
                    Err(e) => return ToolResult::err(format!("结果提取失败：{e}")),
                };
                let parsed: Vec<serde_json::Value> = serde_json::from_str(&raw).unwrap_or_default();
                if parsed.is_empty() {
                    // 兜底：启发式没抓到（引擎改版/页面结构变化）——回整页正文让模型自己读
                    let (title, text) = session.page_text(max).await.unwrap_or_default();
                    return ToolResult::ok(format!(
                        "搜索已完成（结构化提取未命中，回退整页正文）\n{}",
                        crate::tools::wrap_external_for(
                            "网页",
                            &url,
                            &format!("标题：{title}\n\n{text}"),
                            max
                        )
                    ));
                }
                let mut lines = String::new();
                for (i, it) in parsed.iter().take(10).enumerate() {
                    lines.push_str(&format!(
                        "{}. {}\n   {}\n   {}\n",
                        i + 1,
                        it.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        it.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                        it.get("snippet").and_then(|v| v.as_str()).unwrap_or("")
                    ));
                }
                ToolResult::ok(format!(
                    "搜索「{query}」（{engine}）结果：\n\n{}\n提示：需要某条的完整内容用 browser open 打开其 URL。",
                    crate::tools::wrap_external_for("网页搜索", &url, &lines, max)
                ))
            }
            other => ToolResult::err(format!(
                "未知 browser 操作: {other}（支持 open / search / text / observe / locate / click / fill / select / check / key / scroll / tabs / tab_open / tab_select / tab_close / dialog / upload / download / wait / eval / screenshot / close）"
            )),
        }
    }
}
