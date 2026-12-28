//! 完全本地的双平台点播路由验收；不持有真实平台凭据。

use super::*;
use axum::{extract::State, http::Uri, response::IntoResponse};

const BVID: &str = "BV1xx411c7mD";
const YTID: &str = "dQw4w9WgXcQ";

fn core() -> Arc<Core> {
    let dir = std::env::temp_dir().join(format!("exm-video-route-{}", exm_core::types::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = exm_core::config::ExmConfig::load(&dir);
    cfg.use_mock = true;
    cfg.memory_enabled = false;
    cfg.security.approval_wait_secs = 0;
    Arc::new(Core::with_config(cfg).unwrap())
}

fn channel(kind: &str, id: &str) -> Channel {
    serde_json::from_value(json!({
        "id": id, "type": kind, "enabled": true, "createdAt": "",
        "config": {
            "watch":"false", "comment":"false", "reply":"false", "dryRun":"true",
            "apiKey":"local-fixture-key", "sessdata":format!("local-{id}")
        }
    }))
    .unwrap()
}

#[derive(Clone, Debug)]
struct Request {
    path: String,
    query: BTreeMap<String, String>,
    cookie: String,
}

#[derive(Clone)]
struct FixtureState {
    requests: Arc<Mutex<Vec<Request>>>,
    base: String,
    short_location: Arc<Mutex<String>>,
    wrong_view: Arc<std::sync::atomic::AtomicBool>,
    wrong_subtitle: Arc<std::sync::atomic::AtomicBool>,
    png: Vec<u8>,
}

struct Fixture {
    base: String,
    state: FixtureState,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([7, 41, 95])))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let state = FixtureState {
            requests: Arc::new(Mutex::new(Vec::new())),
            base: base.clone(),
            short_location: Arc::new(Mutex::new(format!(
                "https://www.bilibili.com/video/{BVID}?p=2"
            ))),
            wrong_view: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            wrong_subtitle: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            png: png.into_inner(),
        };
        let app = axum::Router::new()
            .fallback(axum::routing::get(Self::get))
            .with_state(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            state,
            server,
        }
    }

    async fn get(
        State(state): State<FixtureState>,
        uri: Uri,
        headers: axum::http::HeaderMap,
    ) -> axum::response::Response {
        let url = reqwest::Url::parse(&format!("http://fixture{uri}")).unwrap();
        let query: BTreeMap<String, String> = url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        let cookie = headers
            .get("cookie")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        state.requests.lock().push(Request {
            path: uri.path().into(),
            query: query.clone(),
            cookie: cookie.clone(),
        });
        let data = match uri.path() {
            "/api.bilibili.com/x/web-interface/view" => json!({"code":0,"data":{
                "bvid": if state.wrong_view.load(std::sync::atomic::Ordering::SeqCst) { "BV1qDHF69EiZ" } else { query.get("bvid").map(String::as_str).unwrap_or_default() },
                "aid":170001,"cid":42,"duration":120,
                "title":format!("本地 B站 {cookie}"), "desc":"真实夹具简介",
                "owner":{"name":"B站作者"},"stat":{"view":42}
            }}),
            "/www.googleapis.com/youtube/v3/videos" => json!({"items":[{
                "id":query.get("id"), "snippet":{"title":"本地 YouTube", "channelTitle":"YT频道","description":"本地夹具简介"},
                "statistics":{"viewCount":"84"},"contentDetails":{"duration":"PT2M"}
            }]}),
            "/api.bilibili.com/x/web-interface/search/type" => json!({"code":0,"data":{"result":[{
                "bvid": BVID,"title":"B站搜索结果","author":"B站作者","play":1
            }]}}),
            "/www.googleapis.com/youtube/v3/search" => json!({"items":[{
                "id":{"videoId":YTID},"snippet":{"title":"YT搜索结果","channelTitle":"YT作者"}
            }]}),
            "/api.bilibili.com/x/web-interface/card" => {
                json!({"code":0,"data":{"card":{"name":"本地UP主"},"archive":[]}})
            }
            "/www.googleapis.com/youtube/v3/channels" => {
                json!({"items":[{"snippet":{"title":"本地频道"},"statistics":{}}]})
            }
            "/b23.tv/local-short" => {
                return axum::response::Redirect::temporary(&state.short_location.lock())
                    .into_response()
            }
            "/api.bilibili.com/x/player/v2" => json!({"code":0,"data":{
                "bvid":query.get("bvid"),
                "cid":if state.wrong_subtitle.load(std::sync::atomic::Ordering::SeqCst) { 43 } else { 42 },
                "subtitle":{"subtitles":[{"id_str":"local-track","lan":"zh-CN","subtitle_url":format!("{}/subtitle.json",state.base)}]}
            }}),
            "/subtitle.json" => {
                json!({"body":(0..250).map(|i|json!({"from":i as f64/4.0,"to":(i+1) as f64/4.0,"content":format!("{BVID} 本地字幕第{i}句")})).collect::<Vec<_>>()})
            }
            "/api.bilibili.com/x/player/videoshot" => json!({"code":0,"data":{
                "image":[format!("{}/sheet.png",state.base)],"img_x_len":1,"img_y_len":1,"img_x_size":1,"img_y_size":1,"index":[0]
            }}),
            "/sheet.png" => {
                return ([(axum::http::header::CONTENT_TYPE, "image/png")], state.png)
                    .into_response()
            }
            "/www.googleapis.com/youtube/v3/captions" => json!({"items":[]}),
            other => panic!("夹具未声明的请求：{other}"),
        };
        axum::Json(data).into_response()
    }

    fn count(&self) -> usize {
        self.state.requests.lock().len()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 双平台短链只展开一层_缓存按会话隔离且冲突不请求目标平台() {
    let fixture = Fixture::start().await;
    VIDEO_HTTP_FIXTURE
        .scope(fixture.base.clone(), async {
            let core = core();
            platform::save_channels(
                &core,
                &[channel("bilibili", "bili"), channel("youtube", "yt")],
            )
            .unwrap();
            reconcile_ondemand(&core);
            let gateway = core.orchestrator().tools.clone();
            let first = core.create_session("短链缓存A").unwrap().id;
            let second = core.create_session("短链缓存B").unwrap().id;
            for sid in [&first, &first, &second] {
                let result = gateway
                    .execute_named(
                        "machina",
                        sid,
                        &[],
                        "video__summary",
                        &json!({"videoId":"b23.tv/local-short"}),
                    )
                    .await;
                assert!(
                    result.ok && result.output.contains("本地 B站"),
                    "{} {:?}",
                    result.output,
                    result.error
                );
            }
            assert_eq!(
                fixture
                    .state
                    .requests
                    .lock()
                    .iter()
                    .filter(|r| r.path.starts_with("/b23.tv/"))
                    .count(),
                2
            );
            assert!(fixture
                .state
                .requests
                .lock()
                .iter()
                .filter(|r| r.path.ends_with("/view"))
                .all(|r| r.query.get("bvid").map(String::as_str) == Some(BVID)));
            let count = fixture.count();
            let result = gateway
                .execute_named(
                    "machina",
                    &first,
                    &[],
                    "video__summary",
                    &json!({"videoId":"b23.tv/local-short","platform":"youtube"}),
                )
                .await;
            assert!(!result.ok && result.error.unwrap().contains("冲突"));
            assert_eq!(fixture.count(), count);
            for location in [
                format!("https://www.youtube.com/watch?v={YTID}"),
                format!("https://evil.test/bilibili.com/video/{BVID}"),
                "https://b23.tv/second-hop".into(),
                format!("{}/second-hop", fixture.base),
            ] {
                *fixture.state.short_location.lock() = location;
                let count = fixture.count();
                assert!(expand_b23("//b23.tv/local-short").await.is_none());
                assert_eq!(
                    fixture.count(),
                    count + 1,
                    "只读取第一层 Location，不请求目标或另一平台"
                );
            }
            drop_session(&first);
            drop_session(&second);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 合并工具在watch关闭时仍能点播_字幕与抽帧保留视频和项目归属() {
    let fixture = Fixture::start().await;
    VIDEO_HTTP_FIXTURE
        .scope(fixture.base.clone(), async {
            let core = core();
            let channels = [channel("bilibili", "bili"), channel("youtube", "yt")];
            platform::save_channels(&core, &channels).unwrap();
            assert!(watch_channels(&core).is_empty());
            reconcile_ondemand(&core);
            let gateway = core.orchestrator().tools.clone();
            let session = core.create_session("字幕点播").unwrap().id;
            let (_, subtitle) = gateway.dynamic_tool("video__subtitle").unwrap();
            let first = subtitle("machina", &session, json!({"videoId":BVID})).await;
            assert!(
                first.ok && first.text.contains("本地字幕第0句"),
                "{}",
                first.text
            );
            let count = fixture.count();
            let page = subtitle("machina", &session, json!({"videoId":BVID,"page":2})).await;
            assert!(page.ok && page.text.contains("本地字幕第120句"));
            assert_eq!(fixture.count(), count, "续页不重新请求字幕");
            let wrong_video = subtitle(
                "machina",
                &session,
                json!({"videoId":"BV1qDHF69EiZ","page":2}),
            )
            .await;
            assert!(!wrong_video.ok);
            let other_session = subtitle(
                "machina",
                "different-session",
                json!({"videoId":BVID,"page":2}),
            )
            .await;
            assert!(!other_session.ok);
            let yt = subtitle("machina", &session, json!({"videoId":YTID})).await;
            assert!(yt.ok && yt.text.contains("YouTube") && !yt.text.contains("本地字幕"));

            let (_, shots) = gateway.dynamic_tool("video__shots").unwrap();
            let project_a = core.config().workspace_root.join("project-a");
            let project_b = core.config().workspace_root.join("project-b");
            for project in [&project_a, &project_b] {
                std::fs::create_dir_all(project).unwrap();
                exm_core::workspace::scope(Some(project.to_path_buf()), async {
                    let result =
                        shots("machina", &session, json!({"videoId":BVID,"count":1})).await;
                    assert!(result.ok && result.images.len() == 1, "{}", result.text);
                    let relative = &result.images[0];
                    assert!(relative.contains(BVID));
                    let image = image::open(project.join(relative)).unwrap().to_rgb8();
                    assert_eq!(image.get_pixel(0, 0).0, [7, 41, 95]);
                    assert!(gateway
                        .read_image_data_url(relative)
                        .unwrap()
                        .starts_with("data:image/png;base64,"));
                })
                .await;
            }
            let count = fixture.count();
            let unsupported = shots("machina", &session, json!({"videoId":YTID})).await;
            assert!(
                unsupported.ok
                    && unsupported.images.is_empty()
                    && unsupported.text.contains("YouTube")
            );
            assert_eq!(fixture.count(), count, "不支持的平台不得被静默路由到 B站");
            fixture
                .state
                .wrong_view
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let result = shots("machina", &session, json!({"videoId":BVID})).await;
            assert!(
                !result.ok && result.images.is_empty() && result.text.contains("来源视频不匹配")
            );
            fixture
                .state
                .wrong_view
                .store(false, std::sync::atomic::Ordering::SeqCst);
            fixture
                .state
                .wrong_subtitle
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let result = subtitle("machina", "wrong-subtitle", json!({"videoId":BVID})).await;
            assert!(!result.ok && result.text.contains("不匹配"));
            drop_session(&session);
            drop_session("different-session");
            drop_session("wrong-subtitle");
        })
        .await;
}

#[test]
fn 点播平台选择_合法标识链接显式参数与冲突() {
    let channels = [channel("bilibili", "bili"), channel("youtube", "yt")];
    for (input, platform) in [
        (BVID, "bilibili"),
        ("av170001", "bilibili"),
        (YTID, "youtube"),
        (
            "https://www.bilibili.com/video/BV1xx411c7mD?p=2",
            "bilibili",
        ),
        ("b23.tv/local-short", "bilibili"),
        (
            "https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
            "youtube",
        ),
        ("https://youtu.be/dQw4w9WgXcQ", "youtube"),
        ("https://m.youtube.com/shorts/dQw4w9WgXcQ", "youtube"),
    ] {
        let selected =
            select_ondemand_channel(&channels, "video__summary", &json!({"videoId":input}))
                .unwrap();
        assert_eq!(selected.kind, platform, "{input}");
        assert!(requested_platform("video__summary", &json!({"videoId":input,"platform":if platform == "bilibili" {"youtube"} else {"bilibili"}})).is_err());
    }
    for args in [
        json!({"query":"Rust"}),
        json!({"uploaderId":"123"}),
        json!({"videoId":"未知标识"}),
        json!({"videoId":"av123456789"}),
        json!({"videoId":"BVinvalid!"}),
    ] {
        assert!(select_ondemand_channel(&channels, "video__summary", &args)
            .unwrap_err()
            .to_string()
            .contains("平台不明确"));
    }
    for input in [
        "https://evil.test/bilibili.com/video/BV1xx411c7mD",
        "https://youtube.com.evil.test/watch?v=dQw4w9WgXcQ",
        "https://youtu.be@evil.test/dQw4w9WgXcQ",
    ] {
        assert!(
            select_ondemand_channel(&channels, "video__summary", &json!({"videoId":input}))
                .is_err(),
            "不能猜测伪装主机：{input}"
        );
    }
    assert_eq!(
        select_ondemand_channel(
            &channels,
            "video__search",
            &json!({"query":"Rust","platform":"YouTube"})
        )
        .unwrap()
        .id,
        "yt"
    );
    assert!(requested_platform("video__search", &json!({"platform":"other"})).is_err());
    assert!(requested_platform("video__search", &json!({"platform":true})).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 双平台注册顺序不覆盖_真实网关请求分别到达本地平台接口() {
    let fixture = Fixture::start().await;
    VIDEO_HTTP_FIXTURE
        .scope(fixture.base.clone(), async {
            for reverse in [false, true] {
                let core = core();
                let mut channels = vec![channel("bilibili", "bili"), channel("youtube", "yt")];
                if reverse {
                    channels.reverse();
                }
                platform::save_channels(&core, &channels).unwrap();
                reconcile_ondemand(&core);
                reconcile_ondemand(&core);
                let gateway = core.orchestrator().tools.clone();
                let specs = gateway.custom_specs_for("machina");
                let names: Vec<_> = specs
                    .iter()
                    .filter(|spec| spec.name.starts_with("video__"))
                    .map(|spec| spec.name.clone())
                    .collect();
                assert_eq!(names.len(), 9);
                assert_eq!(names.iter().collect::<BTreeSet<_>>().len(), 9);
                let session = core.create_session("本地路由验收").unwrap().id;
                for (video, marker) in [
                    (BVID, "本地 B站"),
                    (YTID, "本地 YouTube"),
                    (
                        "https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
                        "本地 YouTube",
                    ),
                ] {
                    let result = gateway
                        .execute_named(
                            "machina",
                            &session,
                            &[],
                            "video__summary",
                            &json!({"videoId":video}),
                        )
                        .await;
                    assert!(
                        result.ok && result.output.contains(marker),
                        "{} {:?}",
                        result.output,
                        result.error
                    );
                }
                let count = fixture.count();
                for (name, args) in [
                    ("video__search", json!({"query":"Rust"})),
                    ("video__search", json!({"query":"Rust","videoId":BVID})),
                    ("video__uploader", json!({"uploaderId":"123"})),
                    (
                        "video__summary",
                        json!({"videoId":BVID,"platform":"youtube"}),
                    ),
                ] {
                    let result = gateway
                        .execute_named("machina", &session, &[], name, &args)
                        .await;
                    assert!(!result.ok, "歧义/冲突必须拒绝：{name}");
                }
                assert_eq!(fixture.count(), count, "歧义/冲突不得请求任意平台");
                for platform in ["bilibili", "youtube"] {
                    let (spec, _) = gateway.dynamic_tool("video__search").unwrap();
                    assert!(spec.parameters["required"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("platform")));
                    let result = gateway
                        .execute_named(
                            "machina",
                            &session,
                            &[],
                            "video__search",
                            &json!({"query":"Rust","platform":platform}),
                        )
                        .await;
                    assert!(result.ok, "{:?}", result.error);
                }
                let requests = fixture.state.requests.lock();
                assert!(requests.iter().any(|req| req.path.ends_with("/view")
                    && req.query.get("bvid").map(String::as_str) == Some(BVID)
                    && req.cookie.contains("local-bili")));
                assert!(requests.iter().any(|req| req.path.ends_with("/videos")
                    && req.query.get("id").map(String::as_str) == Some(YTID)));
                drop(requests);
                drop_session(&session);
            }
        })
        .await;
    assert_eq!(fixture.count(), 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 双平台重建与禁用_旧工具不转投且失效审批拒绝() {
    let fixture = Fixture::start().await;
    VIDEO_HTTP_FIXTURE
        .scope(fixture.base.clone(), async {
            let core = core();
            let weak = Arc::downgrade(&core);
            core.set_gateway_dynamic_rebinder(Arc::new(move |_| {
                if let Some(core) = weak.upgrade() {
                    reconcile_ondemand(&core);
                }
            }));
            let bili = channel("bilibili", "bili");
            let yt = channel("youtube", "yt");
            platform::save_channels(&core, &[bili.clone(), yt.clone()]).unwrap();
            reconcile_ondemand(&core);
            core.apply_config((*core.config()).clone()).unwrap();
            let gateway = core.orchestrator().tools.clone();
            assert_eq!(
                gateway
                    .dynamic_tool_names()
                    .iter()
                    .filter(|name| name.starts_with("video__"))
                    .count(),
                9
            );
            let session = core.create_session("重建与禁用").unwrap().id;
            let before = fixture.count();
            for (video, marker) in [(BVID, "本地 B站"), (YTID, "本地 YouTube")] {
                let result = gateway
                    .execute_named(
                        "machina",
                        &session,
                        &[],
                        "video__summary",
                        &json!({"videoId":video}),
                    )
                    .await;
                assert!(
                    result.ok && result.output.contains(marker),
                    "{} {:?}",
                    result.output,
                    result.error
                );
            }
            assert_eq!(fixture.count(), before + 2);

            let (_, old_summary) = gateway.dynamic_tool("video__summary").unwrap();
            // 尚未对账时，模型已经拿到的闭包也必须重验当前通道状态。
            let mut off = bili.clone();
            off.enabled = false;
            platform::save_channels(&core, &[off, yt.clone()]).unwrap();
            let before = fixture.count();
            let stale = old_summary("machina", &session, json!({"videoId":BVID})).await;
            assert!(!stale.ok && stale.text.contains("停用"));
            let replacement = channel("bilibili", "replacement");
            platform::save_channels(&core, &[replacement, yt.clone()]).unwrap();
            let stale = old_summary("machina", &session, json!({"videoId":BVID})).await;
            assert!(!stale.ok && stale.text.contains("已删除"));
            assert_eq!(
                fixture.count(),
                before,
                "原通道失效时不能静默切换同平台账号"
            );

            platform::save_channels(&core, std::slice::from_ref(&yt)).unwrap();
            reconcile_ondemand(&core);
            let before = fixture.count();
            let disabled = gateway
                .execute_named(
                    "machina",
                    &session,
                    &[],
                    "video__summary",
                    &json!({"videoId":BVID}),
                )
                .await;
            assert!(!disabled.ok && disabled.error.unwrap().contains("没有启用"));
            assert_eq!(fixture.count(), before, "停用 B站后不得转投 YouTube");
            let still_live = gateway
                .execute_named(
                    "machina",
                    &session,
                    &[],
                    "video__summary",
                    &json!({"videoId":YTID}),
                )
                .await;
            assert!(still_live.ok && still_live.output.contains("本地 YouTube"));

            let invalid_approval = json!({
                "channelId":"yt", "platform":"bilibili", "videoId":BVID,
                "text":"失效审批不应代发", "replyTo":null, "automatic":false
            });
            let error = execute_act_payload(&core, &invalid_approval.to_string())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("平台"), "{error}");
            // 配置重建中的插件禁用同样约束已捕获的旧闭包。
            let (_, yt_summary) = gateway.dynamic_tool("video__summary").unwrap();
            let mut cfg = (*core.config()).clone();
            cfg.plugins.state.insert("video".into(), false);
            core.apply_config(cfg).unwrap();
            let before = fixture.count();
            let disabled = yt_summary("machina", &session, json!({"videoId":YTID})).await;
            assert!(!disabled.ok && disabled.text.contains("视频插件已停用"));
            assert_eq!(fixture.count(), before);
            platform::save_channels(&core, &[]).unwrap();
            reconcile_ondemand(&core);
            let no_channels = gateway
                .execute_named(
                    "machina",
                    &session,
                    &[],
                    "video__summary",
                    &json!({"videoId":YTID}),
                )
                .await;
            let no_channels_error = no_channels.error.unwrap_or_default();
            assert!(
                !no_channels.ok
                    && !no_channels_error.contains("未知视频工具")
                    && (no_channels_error.contains("通道")
                        || no_channels_error.contains("视频插件")),
                "应明确报告通道不可用：{no_channels_error}"
            );
            drop_session(&session);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 单平台点播保留旧参数_搜索与上传者查询无需平台且拒绝另一平台() {
    let fixture = Fixture::start().await;
    VIDEO_HTTP_FIXTURE
        .scope(fixture.base.clone(), async {
            for (kind, video, other, marker) in [
                ("bilibili", BVID, YTID, "本地UP主"),
                ("youtube", YTID, BVID, "本地频道"),
            ] {
                let core = core();
                platform::save_channels(&core, &[channel(kind, "only")]).unwrap();
                reconcile_ondemand(&core);
                let gateway = core.orchestrator().tools.clone();
                let session = core.create_session("单平台兼容").unwrap().id;
                for (name, args, expected) in [
                    ("video__summary", json!({"videoId":video}), "本地"),
                    ("video__search", json!({"query":"Rust"}), "搜索结果"),
                    (
                        "video__uploader",
                        json!({"uploaderId":"local-uploader"}),
                        marker,
                    ),
                ] {
                    let (spec, _) = gateway.dynamic_tool(name).unwrap();
                    assert_eq!(
                        spec.parameters["properties"]["platform"]["enum"],
                        json!([kind])
                    );
                    assert!(!spec.parameters["required"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("platform")));
                    let result = gateway
                        .execute_named("machina", &session, &[], name, &args)
                        .await;
                    assert!(
                        result.ok && result.output.contains(expected),
                        "{kind} {name}: {} {:?}",
                        result.output,
                        result.error
                    );
                }
                let count = fixture.count();
                let result = gateway
                    .execute_named(
                        "machina",
                        &session,
                        &[],
                        "video__summary",
                        &json!({"videoId":other}),
                    )
                    .await;
                assert!(!result.ok && result.error.unwrap_or_default().contains("没有启用"));
                assert_eq!(fixture.count(), count);
                drop_session(&session);
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 双平台真实待审单在安全配置变更后失败_拒绝不调用代发且不写配额() {
    let fixture = Fixture::start().await;
    VIDEO_HTTP_FIXTURE
        .scope(fixture.base.clone(), async {
            let core = core();
            let weak = Arc::downgrade(&core);
            let callbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls = callbacks.clone();
            core.register_video_act_executor(Arc::new(move |payload| {
                let weak = weak.clone();
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    execute_act_payload(&weak.upgrade().unwrap(), &payload).await
                })
            }));
            for (kind, video, other) in
                [("bilibili", BVID, "youtube"), ("youtube", YTID, "bilibili")]
            {
                for (change, reason) in [
                    ("comment", "未开启评论"),
                    ("disabled", "通道已停用"),
                    ("deleted", "通道不存在"),
                    ("platform", "平台"),
                    ("dryRun", "演练模式"),
                    ("watch", "主动观看已关闭"),
                    ("deny", "未发送"),
                ] {
                    let mut selected = channel(kind, "selected");
                    selected.config.insert("comment".into(), "true".into());
                    selected.config.insert("dryRun".into(), "false".into());
                    selected.config.insert("approval".into(), "always".into());
                    selected
                        .config
                        .insert("watch".into(), (change == "watch").to_string());
                    let alternate = channel(other, "alternate");
                    platform::save_channels(&core, &[selected.clone(), alternate.clone()]).unwrap();
                    reconcile_ondemand(&core);
                    let gateway = core.orchestrator().tools.clone();
                    let session = core.create_session("本地待审单").unwrap().id;
                    if change == "watch" {
                        gateway.inject_session_tools(
                            &session,
                            build_watch_injections(&core, &selected),
                        );
                    }
                    let result = gateway
                        .execute_named(
                            "machina",
                            &session,
                            &[],
                            "video__act",
                            &json!({
                                "videoId":video, "comment":"开头的转场很利落"
                            }),
                        )
                        .await;
                    assert!(
                        result.ok && result.output.contains("人工审批"),
                        "{kind} {change}: {} {:?}",
                        result.output,
                        result.error
                    );
                    let pending = core.approval_list(Some("pending"), 10).unwrap();
                    assert_eq!(pending.len(), 1);
                    let req = &pending[0];
                    let payload: Value =
                        serde_json::from_str(req.command.strip_prefix("[video] ").unwrap())
                            .unwrap();
                    assert_eq!(payload["platform"], kind);
                    assert_eq!(payload["channelId"], "selected");
                    assert_eq!(payload["videoId"], video);
                    assert_eq!(payload["automatic"], change == "watch");
                    let updated = match change {
                        "disabled" => {
                            selected.enabled = false;
                            vec![selected, alternate]
                        }
                        "deleted" => vec![alternate],
                        "platform" => {
                            selected.kind = other.into();
                            vec![selected, alternate]
                        }
                        "comment" => {
                            selected.config.insert("comment".into(), "false".into());
                            vec![selected, alternate]
                        }
                        "dryRun" => {
                            selected.config.insert("dryRun".into(), "true".into());
                            vec![selected, alternate]
                        }
                        "watch" => {
                            selected.config.insert("watch".into(), "false".into());
                            vec![selected, alternate]
                        }
                        _ => vec![selected, alternate],
                    };
                    platform::save_channels(&core, &updated).unwrap();
                    let count = fixture.count();
                    let calls = callbacks.load(std::sync::atomic::Ordering::SeqCst);
                    let decided = core
                        .approval_decide(&req.id, change != "deny")
                        .await
                        .unwrap();
                    assert_eq!(
                        decided.status,
                        if change == "deny" { "denied" } else { "failed" }
                    );
                    assert!(
                        decided
                            .result
                            .as_deref()
                            .unwrap_or_default()
                            .contains(reason),
                        "{kind} {change}: {:?}",
                        decided.result
                    );
                    assert_eq!(
                        callbacks.load(std::sync::atomic::Ordering::SeqCst),
                        calls + usize::from(change != "deny")
                    );
                    assert_eq!(fixture.count(), count, "失效审批或拒绝不得发出任何后续请求");
                    let persisted = core.store.get_approval(&req.id).unwrap().unwrap();
                    assert_eq!(persisted.status, decided.status);
                    assert_eq!(VideoState::load(&core, "selected").actions_today, 0);
                    assert_eq!(session_state(&session).lock().acted, 0);
                    gateway.clear_session_tools(&session);
                    drop_session(&session);
                }
            }
        })
        .await;
}

/// 开发回归，留待统一测试阶段；只读夹具从不接受外部POST。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 双平台关闭演练或批准旧草案均不取得媒体外发权() {
    let fixture = Fixture::start().await;
    VIDEO_HTTP_FIXTURE
        .scope(fixture.base.clone(), async {
            let core = core();
            let weak = Arc::downgrade(&core);
            core.register_video_act_executor(Arc::new(move |payload| {
                let weak = weak.clone();
                Box::pin(
                    async move { execute_act_payload(&weak.upgrade().unwrap(), &payload).await },
                )
            }));
            for (kind, video) in [("bilibili", BVID), ("youtube", YTID)] {
                for approval in ["off", "always"] {
                    let mut selected = channel(kind, "selected");
                    for (key, value) in [
                        ("comment", "true"),
                        ("reply", "true"),
                        ("dryRun", "false"),
                        ("approval", approval),
                    ] {
                        selected.config.insert(key.into(), value.into());
                    }
                    // 合成字符串不是实际账号；拒绝必须发生在写凭据或指纹养护之前。
                    selected
                        .config
                        .insert("biliJct".into(), "fixture-not-a-credential".into());
                    selected
                        .config
                        .insert("accessToken".into(), "fixture-not-a-credential".into());
                    platform::save_channels(&core, std::slice::from_ref(&selected)).unwrap();
                    reconcile_ondemand(&core);
                    let gateway = core.orchestrator().tools.clone();
                    let session = core.create_session("本地外发否定矩阵").unwrap().id;
                    let result = gateway
                        .execute_named(
                            "machina",
                            &session,
                            &[],
                            "video__act",
                            &json!({"videoId":video,"comment":"开头的转场很利落"}),
                        )
                        .await;
                    if approval == "off" {
                        assert!(!result.ok, "缺独立owner不能当作发送成功");
                        assert!(result
                            .error
                            .as_deref()
                            .unwrap_or_default()
                            .contains("media_delivery_owner_missing"));
                    } else {
                        assert!(
                            result.ok
                                && result.output.contains("人工审批")
                                && result.output.contains("不会发布")
                        );
                        let pending = core.approval_list(Some("pending"), 10).unwrap();
                        assert_eq!(pending.len(), 1);
                        let before = fixture.count();
                        let decided = core.approval_decide(&pending[0].id, true).await.unwrap();
                        assert_eq!(decided.status, "failed");
                        assert!(decided
                            .result
                            .as_deref()
                            .unwrap_or_default()
                            .contains("media_delivery_owner_missing"));
                        assert_eq!(
                            fixture.count(),
                            before,
                            "批准旧草案也不读取写凭据或发起后续请求"
                        );
                    }
                    assert_eq!(VideoState::load(&core, "selected").actions_today, 0);
                    assert_eq!(session_state(&session).lock().acted, 0);
                    // 中央分发与两种底层写函数分别拒绝，不能绕过工具层。
                    let item = VideoItem {
                        platform: kind.into(),
                        id: video.into(),
                        aid: Some(170001),
                        title: String::new(),
                        description: String::new(),
                        author: String::new(),
                        views: 0,
                    };
                    let before = fixture.count();
                    for reply in [None, Some("seen-local-comment")] {
                        for error in [
                            post_comment(&selected, &item, "local draft", reply)
                                .await
                                .unwrap_err(),
                            bili_post_comment(&selected, 170001, "local draft", reply)
                                .await
                                .unwrap_err(),
                            yt_post_comment(&selected, &item, "local draft", reply)
                                .await
                                .unwrap_err(),
                        ] {
                            let error = error
                                .downcast_ref::<exm_core::media_delivery::MediaError>()
                                .expect("稳定媒体拒绝类型");
                            assert_eq!(error.code, "blocked");
                            assert!(!error.retry_automatically);
                            assert!(!error.commit_unconfirmed);
                        }
                    }
                    assert_eq!(fixture.count(), before);
                    gateway.clear_session_tools(&session);
                    drop_session(&session);
                }
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 自动观看会话仍绑定原通道_明确跨平台输入不能重定向() {
    let fixture = Fixture::start().await;
    VIDEO_HTTP_FIXTURE
        .scope(fixture.base.clone(), async {
            let core = core();
            let mut original = channel("bilibili", "original");
            original.config.insert("watch".into(), "true".into());
            let secondary = channel("bilibili", "secondary");
            let yt = channel("youtube", "yt");
            platform::save_channels(&core, &[secondary, yt, original.clone()]).unwrap();
            reconcile_ondemand(&core);
            let gateway = core.orchestrator().tools.clone();
            let session = core.create_session("绑定原通道").unwrap().id;
            gateway.inject_session_tools(&session, build_watch_injections(&core, &original));
            let result = gateway
                .execute_named(
                    "video",
                    &session,
                    &[],
                    "video__summary",
                    &json!({"videoId":BVID}),
                )
                .await;
            assert!(
                result.ok && result.output.contains("local-original"),
                "{} {:?}",
                result.output,
                result.error
            );
            let count = fixture.count();
            for args in [
                json!({"videoId":YTID}),
                json!({"platform":"youtube","videoId":YTID}),
            ] {
                let result = gateway
                    .execute_named("video", &session, &[], "video__summary", &args)
                    .await;
                assert!(!result.ok && result.error.unwrap().contains("冲突"));
            }
            assert_eq!(fixture.count(), count);
            gateway.clear_session_tools(&session);
            drop_session(&session);

            // YouTube 未注入 shots；即便全局工具存在，也不能借此跨到 B站。
            let mut yt = channel("youtube", "yt");
            yt.config.insert("watch".into(), "true".into());
            platform::save_channels(&core, &[original, yt.clone()]).unwrap();
            let session = core.create_session("禁止全局回落").unwrap().id;
            gateway.inject_session_tools(&session, build_watch_injections(&core, &yt));
            let result = gateway
                .execute_named(
                    "video",
                    &session,
                    &[],
                    "video__shots",
                    &json!({"videoId":BVID}),
                )
                .await;
            assert!(!result.ok && result.error.unwrap().contains("不能回落"));
            register_act_gate(
                &session,
                ActGate::from_settings(&Settings::from_channel(&yt), 0),
            );
            gateway.clear_session_tools(&session);
            // 网关重建暂未恢复会话工具时，仍不能把自动轮次当成普通点播。
            let result = gateway
                .execute_named(
                    "video",
                    &session,
                    &[],
                    "video__summary",
                    &json!({"videoId":YTID}),
                )
                .await;
            assert!(!result.ok && result.error.unwrap().contains("不能回落"));
            assert_eq!(fixture.count(), count);
            drop_act_gate(&session);
            drop_session(&session);
        })
        .await;
}
