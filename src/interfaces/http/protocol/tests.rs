use super::*;

/// 测试辅助：把可失败的沙盒操作原样转发给内置的 `DebugHttpService`。
///
/// 刻意用宏而不是给 `HttpDebugPort` 加默认实现：生产端口必须逐条显式接线，
/// 默认实现会让漏接的端口在运行期静默变成"接口成功、但什么都没做"。
/// 领域错误到 HTTP 错误的映射由 `From<DebugServiceError>` 统一承担。
macro_rules! forward_test_sandbox {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)+) => {
        $(
            fn $name(&self, $($arg: $ty),*) -> Result<$ret, HttpCommandError> {
                self.sandbox.$name($($arg),*).map_err(Into::into)
            }
        )+
    };
}

#[path = "bridge_contract_tests.rs"]
mod readonly_bridge_contract_tests;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::time::Duration;

use crate::features::card_games::CardGameSnapshot;
use crate::features::hall::HallRuntimeState;
use crate::features::idiom_chain::IdiomChainSnapshot;
use crate::features::number_bomb::NumberBombSnapshot;
use crate::features::playback::{
    PlaybackRuntimeState, PlayerStatus, SongRequestLeaderboardEntry, test_candidate, test_track,
};
use crate::features::startup::{StartupSource, StartupTaskKind};
use crate::features::turtle_soup::{TurtleSoupAppendReceipt, TurtleSoupSnapshot};
use crate::features::undercover::UndercoverSnapshot;
use crate::interfaces::http::facade::ApplicationHttpCommandFacade;
use crate::interfaces::http::{
    HttpAiMemoryPort, HttpAiMusicPort, HttpDebugPort, HttpHallPort, HttpLoginPort,
    HttpLoginQrCodeView, HttpLoginStatus, HttpPlayerPort, HttpProviderView, HttpQueryPort,
    HttpTaskPort,
};
use crate::runtime::chat_listener::ChatListenerState;
use crate::runtime::player_io::SearchCandidate;
use crate::runtime::scheduler::{DiagnosticTaskSnapshot, FormalTaskReceipt};
use miliastra_playback::{
    AudioCacheStats, AudioCacheTrackStatus, CachedTrackInfo, CachedTrackPage, KugouAccountStatus,
    KugouListenReport, LoginSession, TrackKey,
};

struct HttpTestDebugPort {
    sandbox: crate::debug_http_service::DebugHttpService,
}

impl HttpDebugPort for HttpTestDebugPort {
    fn enabled(&self) -> bool {
        false
    }
    fn set_enabled(&self, _enabled: bool) -> Result<(), HttpCommandError> {
        Err(HttpCommandError::bad_request("test device unavailable"))
    }
    fn capture(&self) -> Result<Arc<DynamicImage>, HttpCommandError> {
        Err(HttpCommandError::bad_request("test device unavailable"))
    }
    fn window_available(&self) -> Result<bool, HttpCommandError> {
        Err(HttpCommandError::bad_request("test device unavailable"))
    }
    fn ui_state_detail(&self) -> Result<String, HttpCommandError> {
        Err(HttpCommandError::bad_request("test device unavailable"))
    }

    fn read_only_summary(&self) -> Value {
        self.sandbox.read_only_summary()
    }

    forward_test_sandbox! {
        set_read_only_mode(
            enabled: bool,
            state: crate::debug_read_only::ReadOnlyState
        ) -> serde_json::Value;
        read_active(
            request: crate::debug_http_service::ReadOnlyReadRequest
        ) -> serde_json::Value;
        save(task: crate::debug_sandbox::SandboxTask) -> String;
        execute_direct(
            command: crate::debug_sandbox::AtomicCommand
        ) -> crate::debug_sandbox::SandboxRun;
        start(
            request: crate::debug_http_service::DebugRunRequest
        ) -> crate::debug_sandbox::SandboxRun;
        replay(source_id: &str) -> crate::debug_sandbox::SandboxRun;
        advance(id: &str, all: bool) -> crate::debug_sandbox::SandboxRun;
        status_snapshot(id: &str) -> serde_json::Value;
        cancel(id: &str) -> crate::debug_sandbox::SandboxRun;
        evidence(
            id: &str,
            index: Option<usize>
        ) -> Vec<serde_json::Value>;
        tasks() -> Vec<crate::debug_sandbox::SandboxTask>;
        runs() -> Vec<serde_json::Value>;
    }
}

/// /debug/ui-state 是只读查询：必须鉴权；没有真实调试设备时如实报错，
/// 不能返回一个编出来的界面状态。
#[test]
fn debug_ui_state_route_requires_token_and_a_real_debug_device() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();
    let unauthorized = http_get(address, "/debug/ui-state", None);
    assert_eq!(unauthorized.status_line, "HTTP/1.1 401 Unauthorized");
    let unavailable = http_get(address, "/debug/ui-state", Some("secret"));
    assert_eq!(
        unavailable.status_line, "HTTP/1.1 503 Service Unavailable",
        "{}",
        unavailable.body
    );
    assert!(
        !unavailable.body.contains("classified"),
        "接线缺失时不得返回任何分类结果: {}",
        unavailable.body
    );
}

/// 模板目录探针同样要求令牌与真实调试设备：它返回的是"哪个界面成立"的判据，
/// 接不了线时不得返回任何探针结果。
#[test]
fn debug_ui_catalogue_route_requires_token_and_a_real_debug_device() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();
    let unauthorized = http_get(address, "/debug/ui-catalogue", None);
    assert_eq!(unauthorized.status_line, "HTTP/1.1 401 Unauthorized");
    let unavailable = http_get(address, "/debug/ui-catalogue", Some("secret"));
    assert_eq!(
        unavailable.status_line, "HTTP/1.1 503 Service Unavailable",
        "{}",
        unavailable.body
    );
    assert!(
        !unavailable.body.contains("bestScore"),
        "接线缺失时不得返回任何模板得分: {}",
        unavailable.body
    );
}

#[test]
fn debug_http_window_route_requires_a_real_debug_device() {
    let mut state = test_state();
    state.application.debug = Some(Arc::new(HttpTestDebugPort {
        sandbox: crate::debug_http_service::DebugHttpService::default(),
    }));
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();
    let unauthorized = http_get(address, "/debug/window", None);
    assert_eq!(unauthorized.status_line, "HTTP/1.1 401 Unauthorized");
    let response = http_get(address, "/debug/window", Some("secret"));
    assert_ne!(response.status_line, "HTTP/1.1 200 OK");
    server.shutdown().unwrap();
}

#[test]
fn debug_http_state_lists_all_atomic_commands() {
    let mut state = test_state();
    state.application.debug = Some(Arc::new(HttpTestDebugPort {
        sandbox: crate::debug_http_service::DebugHttpService::default(),
    }));
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();
    let unauthorized = http_get(address, "/debug/state", None);
    assert_eq!(unauthorized.status_line, "HTTP/1.1 401 Unauthorized");
    let response = http_get(address, "/debug/state", Some("secret"));
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let value: Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(value["enabled"], false);
    assert_eq!(value["gameInputAllowed"], true);
    let commands = value["commands"].as_array().unwrap();
    for command in [
        "capture",
        "ensure_window",
        "playback_queue_clear",
        "playback_queue_remove_front",
        "task_queue_cancel",
        "wait",
    ] {
        assert!(
            commands.iter().any(|item| item == command),
            "missing {command}"
        );
    }
    server.shutdown().unwrap();
}

/// 直接调试命令与任务模型共用同一个 AtomicCommand：既接受与任务一致的写法，
/// 也继续接受历史上把命令字段平铺在 body 上的旧写法（否则老客户端会静默失效）。
/// 这两种写法此前是两套独立词表，直接导致"任务模型能跑、/debug/command 不能跑"。
#[test]
fn debug_command_accepts_task_model_shape_and_legacy_shape() {
    use crate::debug_sandbox::AtomicCommand;
    use crate::interfaces::http::ports::HttpDebugCommand;

    let cases: [(serde_json::Value, AtomicCommand); 6] = [
        // 与任务模型一致：单元变体就是裸字符串，结构变体是单键对象。
        (
            serde_json::json!({"command": "capture"}),
            AtomicCommand::Capture,
        ),
        (
            serde_json::json!({"command": "playback_pause"}),
            AtomicCommand::PlaybackPause,
        ),
        (
            serde_json::json!({"command": {"wait": {"milliseconds": 5}}}),
            AtomicCommand::Wait { milliseconds: 5 },
        ),
        (
            serde_json::json!({"command": {"playback_set_volume": {"volume": 30}}}),
            AtomicCommand::PlaybackSetVolume { volume: 30 },
        ),
        // 旧写法：字段平铺，仍必须可用。
        (
            serde_json::json!({"command": "click", "x": 3, "y": 4}),
            AtomicCommand::Click { x: 3, y: 4 },
        ),
        (
            serde_json::json!({"command": "wait", "milliseconds": 5}),
            AtomicCommand::Wait { milliseconds: 5 },
        ),
    ];

    for (value, expected) in cases {
        let command: HttpDebugCommand = serde_json::from_value(value.clone())
            .unwrap_or_else(|error| panic!("无法解析 {value}: {error}"));
        assert_eq!(command.into_atomic(), expected, "解析结果不符: {value}");
    }
}

/// SSE 事件流：事件必须带 sequence（作为 SSE 的 id），并且能按 since 精确补发。
/// 这里用 drain=true 把无限的流收成有限响应，否则缓冲式测试客户端会一直等下去。
#[test]
fn debug_events_stream_replays_published_events_with_sequence_ids() {
    let mut state = test_state();
    let bus = crate::debug_events::bus();
    let since = bus.latest_sequence();
    let published = bus.publish(
        "test.event",
        serde_json::json!({"marker": "sse-route-test"}),
    );
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();

    // 未授权必须被拒：事件流和其他调试接口一样需要令牌。
    let unauthorized = http_get(address, "/debug/events?drain=true", None);
    assert_eq!(unauthorized.status_line, "HTTP/1.1 401 Unauthorized");

    let response = http_get(
        address,
        &format!("/debug/events?drain=true&since={since}"),
        Some("secret"),
    );
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    assert_eq!(
        response.headers.get("content-type").map(String::as_str),
        Some("text/event-stream"),
        "必须是事件流而不是一次性 JSON"
    );
    assert_eq!(
        response.headers.get("cache-control").map(String::as_str),
        Some("no-store"),
        "SSE 必须禁缓存，否则会被中间层攒成批量轮询"
    );
    assert!(
        response
            .body
            .contains(&format!("id: {}", published.sequence)),
        "事件必须带 sequence 作为 SSE id: {} {}",
        published.sequence,
        response.body
    );
    assert!(response.body.contains("test.event"), "{}", response.body);
    assert!(
        response.body.contains("sse-route-test"),
        "{}",
        response.body
    );

    // since 之后没有新事件时必须补发为空，而不是把旧事件又发一遍。
    let empty = http_get(
        address,
        &format!("/debug/events?drain=true&since={}", published.sequence),
        Some("secret"),
    );
    assert!(
        !empty.body.contains("sse-route-test"),
        "since 之后不应重复投递边界事件: {} {}",
        published.sequence,
        empty.body
    );
}

#[test]
fn debug_command_route_reports_no_frame_unless_capture_is_requested() {
    use crate::runtime::ui::UiDevice;
    /// 任何一次截图都会让这一步失败，因此"命令成功"本身就证明没有截图。
    struct NoScreenshot;
    impl UiDevice for NoScreenshot {
        fn capture(&mut self) -> anyhow::Result<DynamicImage> {
            anyhow::bail!("unexpected screenshot")
        }
        fn close_window(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }
    struct RestoreDebugMode(bool);
    impl Drop for RestoreDebugMode {
        fn drop(&mut self) {
            crate::debug_mode::set_enabled(self.0);
        }
    }
    let runtime = crate::runtime::ui::UiRuntime::start(NoScreenshot, 2).unwrap();
    let _restore = RestoreDebugMode(crate::debug_mode::set_enabled(true));
    let mut state = test_state();
    state.application.debug = Some(Arc::new(HttpTestDebugPort {
        sandbox: crate::debug_http_service::DebugHttpService::new(Some(runtime.handle())),
    }));
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();

    let response = http_post_json(
        address,
        "/debug/command",
        r#"{"command":"wait","milliseconds":0}"#,
        Some("secret"),
    );
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let value: Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["captured"], false);
    assert_eq!(value["width"], 0);
    assert_eq!(value["height"], 0);
    server.shutdown().unwrap();
    assert!(!runtime.shutdown().unwrap().timed_out());
}

#[test]
fn debug_sandbox_http_task_run_evidence_and_token_round_trip() {
    let mut state = test_state();
    state.application.debug = Some(Arc::new(HttpTestDebugPort {
        sandbox: crate::debug_http_service::DebugHttpService::default(),
    }));
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();
    let unauthorized_command =
        http_post_json(address, "/debug/command", r#"{"command":"capture"}"#, None);
    assert_eq!(
        unauthorized_command.status_line,
        "HTTP/1.1 401 Unauthorized"
    );
    let invalid_command = http_post_json(
        address,
        "/debug/command",
        r#"{"command":"wait","milliseconds":30001}"#,
        Some("secret"),
    );
    assert_ne!(invalid_command.status_line, "HTTP/1.1 200 OK");
    let task = json!({"id":"http-fixture","version":1,"description":"test","commands":["capture"],"captureAfterEach":true});
    let unauthorized = http_post_json(address, "/debug/tasks", &task.to_string(), None);
    assert_eq!(unauthorized.status_line, "HTTP/1.1 401 Unauthorized");
    let saved = http_post_json(address, "/debug/tasks", &task.to_string(), Some("secret"));
    assert_eq!(saved.status_line, "HTTP/1.1 200 OK", "{}", saved.body);
    let invalid = http_post_json(
        address,
        "/debug/run",
        r#"{"taskId":"http-fixture","mode":"live"}"#,
        Some("secret"),
    );
    assert_ne!(invalid.status_line, "HTTP/1.1 200 OK");
    let start = json!({"taskId":"http-fixture","mode":"simulated","expectedVersion":1,"fixture":{"width":2,"height":2,"rgba":[1,2,3,255]},"assertions":[{"index":0,"assertion":{"pixel":{"x":0,"y":0,"rgba":[1,2,3,255],"tolerance":0}}}]});
    let response = http_post_json(address, "/debug/run", &start.to_string(), Some("secret"));
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let value: Value = serde_json::from_str(&response.body).unwrap();
    let run_id = value["run"]["runId"].as_str().expect("run ID");
    let status = http_get(
        address,
        &format!("/debug/run/status?runId={run_id}"),
        Some("secret"),
    );
    assert_eq!(status.status_line, "HTTP/1.1 200 OK");
    let snapshot: Value = serde_json::from_str(&status.body).unwrap();
    assert_eq!(snapshot["task"]["version"], 1);
    assert_eq!(snapshot["task"]["commands"][0], "capture");
    let stepped = http_post(
        address,
        &format!("/debug/run/step?runId={run_id}"),
        Some("secret"),
    );
    assert_eq!(stepped.status_line, "HTTP/1.1 200 OK", "{}", stepped.body);
    let evidence = http_get(
        address,
        &format!("/debug/run/evidence?runId={run_id}"),
        Some("secret"),
    );
    assert_eq!(evidence.status_line, "HTTP/1.1 200 OK", "{}", evidence.body);
    let evidence: Value = serde_json::from_str(&evidence.body).unwrap();
    assert_eq!(evidence["evidence"][0]["command"], "capture");
    assert_eq!(
        evidence["evidence"][0]["assertions"][0],
        start["assertions"][0]["assertion"]
    );
    assert_eq!(evidence["evidence"][0]["result"]["ok"], true);
    assert!(
        evidence["evidence"][0]["imagePngBase64"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    let replay_path = format!("/debug/run/replay?runId={run_id}");
    assert_eq!(
        http_post(address, &replay_path, None).status_line,
        "HTTP/1.1 401 Unauthorized"
    );
    let replay = http_post(address, &replay_path, Some("secret"));
    assert_eq!(replay.status_line, "HTTP/1.1 200 OK", "{}", replay.body);
    let replay: Value = serde_json::from_str(&replay.body).unwrap();
    assert_eq!(replay["sourceRunId"], run_id);
    assert_ne!(replay["run"]["runId"], run_id);
    assert_eq!(replay["run"]["taskVersion"], 1);
    let unsupported = json!({"taskId":"http-fixture","mode":"simulated","fixture":{"width":2,"height":2,"rgba":[1,2,3,255]},"assertions":[{"index":0,"assertion":{"window_available":{"expected":false}}}]});
    let rejected = http_post_json(
        address,
        "/debug/run",
        &unsupported.to_string(),
        Some("secret"),
    );
    assert_ne!(rejected.status_line, "HTTP/1.1 200 OK", "{}", rejected.body);
    let queue_task = json!({"id":"http-queue-state","version":1,"commands":["playback_queue_clear",{"wait":{"milliseconds":0}}],"captureAfterEach":false});
    let saved = http_post_json(
        address,
        "/debug/tasks",
        &queue_task.to_string(),
        Some("secret"),
    );
    assert_eq!(saved.status_line, "HTTP/1.1 200 OK", "{}", saved.body);
    let queue_run = json!({"taskId":"http-queue-state","mode":"simulated","fixture":{"width":1,"height":1,"rgba":[0,0,0,255]},"assertions":[{"index":1,"assertion":{"playback_queue_length":{"expected":0}}}]});
    let response = http_post_json(
        address,
        "/debug/run",
        &queue_run.to_string(),
        Some("secret"),
    );
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let value: Value = serde_json::from_str(&response.body).unwrap();
    let queue_id = value["run"]["runId"].as_str().unwrap();
    let completed = http_post(
        address,
        &format!("/debug/run/all?runId={queue_id}"),
        Some("secret"),
    );
    assert_eq!(
        completed.status_line, "HTTP/1.1 200 OK",
        "{}",
        completed.body
    );
    let completed: Value = serde_json::from_str(&completed.body).unwrap();
    assert_eq!(completed["run"]["status"], "passed");
    assert_eq!(completed["run"]["results"].as_array().unwrap().len(), 2);
    assert!(
        completed["run"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|result| result["ok"] == true)
    );
    let queue_evidence = http_get(
        address,
        &format!("/debug/run/evidence?runId={queue_id}"),
        Some("secret"),
    );
    assert_eq!(
        queue_evidence.status_line, "HTTP/1.1 200 OK",
        "{}",
        queue_evidence.body
    );
    let queue_evidence: Value = serde_json::from_str(&queue_evidence.body).unwrap();
    assert_eq!(
        queue_evidence["evidence"][0]["command"],
        "playback_queue_clear"
    );
    assert_eq!(queue_evidence["evidence"][0]["result"]["ok"], true);
    assert_eq!(
        queue_evidence["evidence"][1]["assertions"][0]["playback_queue_length"]["expected"],
        0
    );
    // UI 状态断言：JSON 必须可解析，并且在尚无分类观测时如实失败而不是伪造通过。
    let ui_task = json!({"id":"http-ui-state","version":1,"commands":[{"wait":{"milliseconds":0}}],"captureAfterEach":false});
    let saved = http_post_json(
        address,
        "/debug/tasks",
        &ui_task.to_string(),
        Some("secret"),
    );
    assert_eq!(saved.status_line, "HTTP/1.1 200 OK", "{}", saved.body);
    let ui_run = json!({"taskId":"http-ui-state","mode":"simulated","fixture":{"width":1,"height":1,"rgba":[0,0,0,255]},"assertions":[{"index":0,"assertion":{"ui_state":{"expected":"primary","stable":true}}}]});
    let response = http_post_json(address, "/debug/run", &ui_run.to_string(), Some("secret"));
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let value: Value = serde_json::from_str(&response.body).unwrap();
    let ui_id = value["run"]["runId"].as_str().unwrap();
    let completed = http_post(
        address,
        &format!("/debug/run/all?runId={ui_id}"),
        Some("secret"),
    );
    assert_eq!(
        completed.status_line, "HTTP/1.1 200 OK",
        "{}",
        completed.body
    );
    let completed: Value = serde_json::from_str(&completed.body).unwrap();
    assert_eq!(completed["run"]["status"], "failed");
    assert!(
        completed["run"]["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("尚无 UI 状态观测")
    );
    let runs = http_get(address, "/debug/runs", Some("secret"));
    let runs: Value = serde_json::from_str(&runs.body).unwrap();
    assert_eq!(runs["runs"].as_array().unwrap().len(), 4);
    server.shutdown().unwrap();
}

#[cfg(feature = "ocr-mnn")]
#[test]
#[ignore = "requires actual local screenshot and CPU MNN assets; run isolated"]
fn debug_http_read_only_actual_frame_mnn_evidence() {
    use crate::debug_read_only::{ReadOnlyState, observer};
    use crate::runtime::ocr::{OcrArgs, OcrPriority, OcrRuntime, ProductionOcrDevice};
    use crate::ui::state::{TemplateUiStateClassifier, UiTemplateArgs};
    use sha2::Digest;
    struct Restore(bool, ReadOnlyState);
    impl Drop for Restore {
        fn drop(&mut self) {
            observer().set_enabled_state(self.0, self.1);
        }
    }
    struct ImageOnly(DynamicImage);
    impl crate::runtime::ui::UiDevice for ImageOnly {
        fn capture(&mut self) -> Result<DynamicImage> {
            Ok(self.0.clone())
        }
    }
    let _restore = Restore(observer().enabled(), observer().state());
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    // 这里原本用 `load_from_root(&root.join("tests/fixtures/config.full.yaml"), root)`：
    // 它需要磁盘上的 YAML 文件，而 `tests/` 不入库，干净检出时该文件不存在。
    // 因此配置源改为编译进二进制的 `bundled_config()`，再手动补上
    // `load_from_root` 原本替我们做的两步路径解析（相对路径按 exe 根解析）。
    let mut config = crate::config::bundled_config();
    config.resolve_runtime_paths(root);
    config.playback.normalize_audio_cache_paths(root);
    assert_eq!(config.ocr.min_confidence, 0.9);
    // 断言随配置源改变：内置配置（与发布包 config.yaml 同源）的后端优先级是
    // `[openvino, cpu]`（OpenVINO 优先、MNN CPU 兜底），旧夹具里是单一 `[cpu]`。
    // 语义仍是"默认优先级最低档包含 CPU 兜底"，不是放宽断言。
    assert_eq!(config.ocr.backend_priority, ["openvino", "cpu"]);
    let actual =
        image::open(root.join("technical-docs/actual-screenshot-test/live/live-01.png")).unwrap();
    let ui = crate::runtime::ui::UiRuntime::start_with_state_classifier(
        ImageOnly(actual),
        8,
        TemplateUiStateClassifier::new(
            UiTemplateArgs::default().resolve(&config.templates, &config.ocr),
            config.screen.clone(),
        ),
        2,
    )
    .unwrap();
    let ocr = OcrRuntime::start(
        ProductionOcrDevice::new(OcrArgs::default().resolve(&config.ocr)).unwrap(),
        8,
    )
    .unwrap();
    let handle = ocr.handle();
    let mut state = test_state();
    state.application.debug = Some(Arc::new(HttpTestDebugPort {
        sandbox: crate::debug_http_service::DebugHttpService::new(Some(ui.handle())).with_ocr(
            Arc::new(move |image| {
                handle
                    .merged_text(image.clone(), 2, OcrPriority::Diagnostic)
                    .map_err(|e| e.to_string())
            }),
        ),
    }));
    let server = start_test_http_server(&mut state, "readonly-test");
    let address = server.local_addr();
    let enabled = http_post_json(
        address,
        "/debug/read-only/mode",
        &json!({"enabled":true,"state":"active"}).to_string(),
        Some("readonly-test"),
    );
    assert_eq!(enabled.status_line, "HTTP/1.1 200 OK", "{}", enabled.body);
    let request = json!({"label":"real-original-command-ocr","ocr":true,"rect":{"x":410,"y":502,"width":378,"height":65}});
    let response = http_post_json(
        address,
        "/debug/read-only/read",
        &request.to_string(),
        Some("readonly-test"),
    );
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let value: Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(
        value["evidence"]["task"]["ocr"]["text"],
        "@点歌Flashbang dance"
    );
    assert_eq!(value["evidence"]["source"]["width"], 1920);
    assert_eq!(value["evidence"]["source"]["height"], 1080);
    assert_eq!(
        observer().bus().latest_sequence(),
        0,
        "active evidence must not be pushed"
    );
    let output = root.join("technical-docs/sandbox-read-only/evidence/actual-frame-mnn");
    fs::create_dir_all(&output).unwrap();
    fs::write(
        output.join("response.json"),
        serde_json::to_vec_pretty(&value).unwrap(),
    )
    .unwrap();
    fs::write(
        output.join("request.json"),
        serde_json::to_vec_pretty(&request).unwrap(),
    )
    .unwrap();
    let bytes = crate::debug_http_service::base64_decode(
        value["evidence"]["source"]["imagePngBase64"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    fs::write(output.join("original.png"), bytes).unwrap();
    fs::write(output.join("provenance.json"),serde_json::to_vec_pretty(&json!({"source":"actual-screenshot-test/live/live-01.png","actualGameCaptureDuringTest":false,"actualBusinessCommandExecuted":false,"confidence":0.9,"backend":"cpu"})).unwrap()).unwrap();
    let frame = ui.handle().latest_frame().expect("active capture source");
    let switched = http_post_json(
        address,
        "/debug/read-only/mode",
        &json!({"enabled":true,"state":"push"}).to_string(),
        Some("readonly-test"),
    );
    assert_eq!(switched.status_line, "HTTP/1.1 200 OK");
    let cursor = observer().bus().latest_sequence();
    crate::debug_events::bus().publish(
        "ordinary.chat",
        json!({"text":"ordinary chat must not push"}),
    );
    let silent = http_get(
        address,
        &format!("/debug/read-only/events?drain=true&since={cursor}"),
        Some("readonly-test"),
    );
    assert!(silent.body.is_empty());
    observer().cache_frame(frame.clone());
    observer().record_immediate(json!({"kind":"test-hook-command","parameters":{"keyword":"Flashbang dance"},"actualBusinessCommandExecuted":false}),Some(frame.captured_at()),"diagnostic hook only".into());
    let pushed = http_get(
        address,
        &format!("/debug/read-only/events?drain=true&since={cursor}"),
        Some("readonly-test"),
    );
    assert_eq!(pushed.status_line, "HTTP/1.1 200 OK");
    assert!(pushed.body.contains("event: readonly.triggered"));
    assert!(!pushed.body.contains("ordinary chat"));
    let event: Value = serde_json::from_str(
        pushed
            .body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap(),
    )
    .unwrap();
    // 推送 evidenceUrl 不带 section：仍是旧兼容**完整包**（与主动读取的完整 POST
    // 响应同形，含 source.imagePngBase64 与 status），不是分页信封。
    // 旧客户端按这个 URL 取完整证据，不能把它变成需要拼接 page.items 的分页包。
    let legacy = http_get(
        address,
        event["evidenceUrl"].as_str().unwrap(),
        Some("readonly-test"),
    );
    assert_eq!(legacy.status_line, "HTTP/1.1 200 OK", "{}", legacy.body);
    let legacy: Value = serde_json::from_str(&legacy.body).unwrap();
    assert_eq!(legacy["ok"], true);
    assert_eq!(legacy["evidence"]["id"], event["id"]);
    assert!(
        legacy["evidence"].get("section").is_none() && legacy["evidence"].get("page").is_none(),
        "no-section GET must not be a paginated section envelope"
    );
    assert_eq!(
        legacy["evidence"]["source"]["pixelSha256"], value["evidence"]["source"]["pixelSha256"],
        "same retained frame pixels as the legacy POST path"
    );
    let inline = legacy["evidence"]["source"]["imagePngBase64"]
        .as_str()
        .expect("legacy full package keeps the inline source PNG");
    assert!(inline.starts_with("iVBOR"));
    assert_eq!(
        format!(
            "{:x}",
            sha2::Sha256::digest(
                image::load_from_memory(&crate::debug_http_service::base64_decode(inline).unwrap())
                    .unwrap()
                    .as_bytes()
            )
        ),
        value["evidence"]["source"]["pixelSha256"],
        "inline legacy PNG decodes back to the exact retained pixels"
    );
    // 显式带 section 才是分页包；同一份证据、同样不内联 PNG。
    let detail = http_get(
        address,
        &format!(
            "{}&section=metadata&cursor=0&limit=10&maxBytes=8192",
            event["evidenceUrl"].as_str().unwrap()
        ),
        Some("readonly-test"),
    );
    let pushpage: Value = serde_json::from_str(&detail.body).unwrap();
    assert!(!detail.body.contains("imagePngBase64"));
    assert_eq!(pushpage["evidence"]["section"], "metadata");
    let metadata_text = pushpage["evidence"]["page"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect::<String>();
    assert_eq!(pushpage["evidence"]["page"]["done"], true);
    let metadata: Value = serde_json::from_str(&metadata_text).unwrap();
    assert_eq!(metadata["source"]["frameId"], frame.id());
    // 两条访问路径必须给出同一条证据、同一个状态，不得一个新包一个旧包。
    assert_eq!(legacy["evidence"]["id"], pushpage["evidence"]["id"]);
    assert_eq!(legacy["evidence"]["status"], metadata["status"]);
    // Decode the explicitly downloaded source PNG, never an inline GET body.
    let url = format!(
        "/debug/read-only/image?id={}",
        event["id"].as_str().unwrap()
    );
    let mut raw = TcpStream::connect(address).unwrap();
    write!(raw,"GET {url} HTTP/1.1\r\nHost: localhost\r\nX-Miliastra-Token: readonly-test\r\nConnection: close\r\n\r\n").unwrap();
    let mut response = Vec::new();
    raw.read_to_end(&mut response).unwrap();
    let boundary = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap()
        + 4;
    let source = image::load_from_memory(&response[boundary..]).unwrap();
    assert_eq!(
        format!("{:x}", sha2::Sha256::digest(source.as_bytes())),
        value["evidence"]["source"]["pixelSha256"]
    );
    let pushvalue = json!({"evidence":metadata});
    fs::write(
        output.join("push-response.json"),
        serde_json::to_vec_pretty(&pushvalue).unwrap(),
    )
    .unwrap();
    fs::write(output.join("events.sse"), pushed.body).unwrap();
    server.shutdown().unwrap();
    assert!(!ui.shutdown().unwrap().timed_out());
    ocr.shutdown().unwrap();
}

#[cfg(windows)]
#[test]
#[ignore = "requires actual game window; changes global read-only mode; run in isolation"]
fn debug_http_read_only_active_live_evidence_smoke() {
    use crate::debug_http_service::base64_decode;
    use crate::debug_read_only::{ReadOnlyState, observer};
    use sha2::Digest;
    struct RestoreMode(bool, ReadOnlyState);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            observer().set_enabled_state(self.0, self.1);
        }
    }
    let _restore = RestoreMode(observer().enabled(), observer().state());
    crate::adapters::windows::dpi::set_process_dpi_awareness();
    let runtime = crate::runtime::ui::UiRuntime::start(
        crate::adapters::windows::WindowsUiDevice::new(crate::config::WindowConfig::default()),
        8,
    )
    .expect("actual UI worker");
    let mut state = test_state();
    state.application.debug = Some(Arc::new(HttpTestDebugPort {
        sandbox: crate::debug_http_service::DebugHttpService::new(Some(runtime.handle())),
    }));
    let server = start_test_http_server(&mut state, "readonly-test");
    let address = server.local_addr();
    let before = (
        crate::debug_mode::enabled(),
        crate::debug_mode::generation(),
    );
    let mode = json!({"enabled":true,"state":"active"}).to_string();
    assert_eq!(
        http_post_json(address, "/debug/read-only/mode", &mode, None).status_line,
        "HTTP/1.1 401 Unauthorized"
    );
    let response = http_post_json(
        address,
        "/debug/read-only/mode",
        &mode,
        Some("readonly-test"),
    );
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let denied = http_post_json(
        address,
        "/debug/command",
        &json!({"press_key":{"key":"Enter"}}).to_string(),
        Some("readonly-test"),
    );
    assert_eq!(
        denied.status_line, "HTTP/1.1 400 Bad Request",
        "{}",
        denied.body
    );
    let response = http_post_json(
        address,
        "/debug/read-only/read",
        &json!({"label":"actual-game-active-read","ocr":false,"rect":null}).to_string(),
        Some("readonly-test"),
    );
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let evidence: Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(evidence["evidence"]["kind"], "active");
    let source = &evidence["evidence"]["source"];
    assert_eq!(
        (
            source["width"].as_u64().unwrap(),
            source["height"].as_u64().unwrap()
        ),
        (1920, 1080)
    );
    assert_eq!(source["canvas"], "rawGame");
    let bytes = base64_decode(source["imagePngBase64"].as_str().unwrap()).unwrap();
    let image = image::load_from_memory(&bytes).unwrap();
    assert_eq!((image.width(), image.height()), (1920, 1080));
    assert_eq!(
        format!("{:x}", sha2::Sha256::digest(image.as_bytes())),
        source["pixelSha256"]
    );
    let original = image.as_bytes().first().copied().unwrap();
    assert!(image.as_bytes().iter().any(|pixel| *pixel != original));
    let since = observer().bus().latest_sequence();
    let events = http_get(
        address,
        &format!("/debug/read-only/events?drain=true&since={since}"),
        Some("readonly-test"),
    );
    assert_eq!(events.status_line, "HTTP/1.1 200 OK");
    assert!(events.body.is_empty(), "active reads must not push events");
    let output = PathBuf::from("technical-docs/sandbox-read-only/evidence/live-active");
    fs::create_dir_all(&output).unwrap();
    fs::write(
        output.join("response.json"),
        serde_json::to_vec_pretty(&evidence).unwrap(),
    )
    .unwrap();
    fs::write(output.join("original.png"), bytes).unwrap();
    fs::write(output.join("requests.json"),serde_json::to_vec_pretty(&json!({"mode":{"enabled":true,"state":"active"},"read":{"label":"actual-game-active-read","ocr":false,"rect":null},"writeRejected":{"press_key":{"key":"Enter"}},"deniedStatus":denied.status_line,"activeSseEvents":0,"scope":"actual live capture through authenticated HTTP; OCR disabled; no business trigger"})).unwrap()).unwrap();
    let after = (
        crate::debug_mode::enabled(),
        crate::debug_mode::generation(),
    );
    assert_eq!(before, after, "read-only must not toggle normal debug mode");
    server.shutdown().unwrap();
    assert!(!runtime.shutdown().unwrap().timed_out());
}

#[cfg(windows)]
#[test]
#[ignore = "requires a visible running game window on the desktop"]
fn debug_http_live_capture_authenticated_read_only_smoke() {
    struct RestoreDebugMode(bool);
    impl Drop for RestoreDebugMode {
        fn drop(&mut self) {
            crate::debug_mode::set_enabled(self.0);
        }
    }
    let runtime = crate::runtime::ui::UiRuntime::start(
        crate::adapters::windows::WindowsUiDevice::new(crate::config::WindowConfig::default()),
        2,
    )
    .expect("start UI worker");
    let _restore = RestoreDebugMode(crate::debug_mode::set_enabled(true));
    let mut state = test_state();
    state.application.debug = Some(Arc::new(HttpTestDebugPort {
        sandbox: crate::debug_http_service::DebugHttpService::new(Some(runtime.handle())),
    }));
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();
    let task = json!({"id":"live-http-capture","version":1,"commands":["capture"],"captureAfterEach":true});
    assert_eq!(
        http_post_json(address, "/debug/tasks", &task.to_string(), Some("secret")).status_line,
        "HTTP/1.1 200 OK"
    );
    let start = json!({"taskId":"live-http-capture","mode":"live","expectedVersion":1});
    assert_eq!(
        http_post_json(address, "/debug/run", &start.to_string(), None).status_line,
        "HTTP/1.1 401 Unauthorized"
    );
    let response = http_post_json(address, "/debug/run", &start.to_string(), Some("secret"));
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let value: Value = serde_json::from_str(&response.body).unwrap();
    let run_id = value["run"]["runId"].as_str().unwrap();
    let completed = http_post(
        address,
        &format!("/debug/run/all?runId={run_id}"),
        Some("secret"),
    );
    assert_eq!(
        completed.status_line, "HTTP/1.1 200 OK",
        "{}",
        completed.body
    );
    assert_eq!(
        serde_json::from_str::<Value>(&completed.body).unwrap()["run"]["status"],
        "passed"
    );
    let status = http_get(
        address,
        &format!("/debug/run/status?runId={run_id}"),
        Some("secret"),
    );
    assert_eq!(status.status_line, "HTTP/1.1 200 OK", "{}", status.body);
    assert_eq!(
        serde_json::from_str::<Value>(&status.body).unwrap()["task"]["commands"][0],
        "capture"
    );
    let evidence = http_get(
        address,
        &format!("/debug/run/evidence?runId={run_id}"),
        Some("secret"),
    );
    assert_eq!(evidence.status_line, "HTTP/1.1 200 OK", "{}", evidence.body);
    let evidence: Value = serde_json::from_str(&evidence.body).unwrap();
    let frame = &evidence["evidence"][0];
    assert_eq!(frame["captured"], true);
    assert!(frame["width"].as_u64().unwrap() > 0);
    assert!(frame["height"].as_u64().unwrap() > 0);
    assert!(
        frame["imagePngBase64"]
            .as_str()
            .is_some_and(|png| png.starts_with("iVBORw0KGgo"))
    );
    server.shutdown().unwrap();
    assert!(!runtime.shutdown().unwrap().timed_out());
}

#[cfg(windows)]
#[test]
#[ignore = "changes global debug mode while testing concurrent loopback requests"]
fn debug_http_live_wait_cancel_smoke() {
    struct RestoreDebugMode(bool);
    impl Drop for RestoreDebugMode {
        fn drop(&mut self) {
            crate::debug_mode::set_enabled(self.0);
        }
    }
    let runtime = crate::runtime::ui::UiRuntime::start(
        crate::adapters::windows::WindowsUiDevice::new(crate::config::WindowConfig::default()),
        2,
    )
    .expect("start UI worker");
    let _restore = RestoreDebugMode(crate::debug_mode::set_enabled(true));
    let mut state = test_state();
    state.application.debug = Some(Arc::new(HttpTestDebugPort {
        sandbox: crate::debug_http_service::DebugHttpService::new(Some(runtime.handle())),
    }));
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();
    let task = json!({"id":"live-cancel-wait","version":1,"commands":[{"wait":{"milliseconds":2000}}],"captureAfterEach":false});
    let saved = http_post_json(address, "/debug/tasks", &task.to_string(), Some("secret"));
    assert_eq!(saved.status_line, "HTTP/1.1 200 OK", "{}", saved.body);
    let start = json!({"taskId":"live-cancel-wait","mode":"live"});
    let started = http_post_json(address, "/debug/run", &start.to_string(), Some("secret"));
    assert_eq!(started.status_line, "HTTP/1.1 200 OK", "{}", started.body);
    let run: Value = serde_json::from_str(&started.body).unwrap();
    let run_id = run["run"]["runId"].as_str().unwrap().to_owned();
    let step_path = format!("/debug/run/all?runId={run_id}");
    let (sent, received) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        sent.send(()).unwrap();
        http_post(address, &step_path, Some("secret"))
    });
    received.recv().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let cancel = http_post(
        address,
        &format!("/debug/run/cancel?runId={run_id}"),
        Some("secret"),
    );
    assert_eq!(cancel.status_line, "HTTP/1.1 200 OK", "{}", cancel.body);
    let completed = worker.join().unwrap();
    assert_eq!(
        completed.status_line, "HTTP/1.1 200 OK",
        "{}",
        completed.body
    );
    let completed: Value = serde_json::from_str(&completed.body).unwrap();
    assert_eq!(completed["run"]["status"], "cancelled");
    assert_eq!(completed["run"]["results"].as_array().unwrap().len(), 1);
    server.shutdown().unwrap();
    assert!(!runtime.shutdown().unwrap().timed_out());
}

#[test]
fn debug_http_archive_restores_tasks_status_evidence_and_replay_after_restart() {
    let path = std::env::temp_dir().join(format!("http-debug-{}.db", Uuid::new_v4()));
    let run_id = {
        let mut state = test_state();
        state.application.debug = Some(Arc::new(HttpTestDebugPort {
            sandbox: crate::debug_http_service::DebugHttpService::with_journal(None, &path)
                .unwrap(),
        }));
        let server = start_test_http_server(&mut state, "secret");
        let address = server.local_addr();
        let task =
            json!({"id":"restart-task","version":1,"commands":["capture"],"captureAfterEach":true});
        assert_eq!(
            http_post_json(address, "/debug/tasks", &task.to_string(), Some("secret")).status_line,
            "HTTP/1.1 200 OK"
        );
        let start = json!({"taskId":"restart-task","mode":"simulated","fixture":{"width":2,"height":2,"rgba":[10,20,30,255]}});
        let response = http_post_json(address, "/debug/run", &start.to_string(), Some("secret"));
        assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
        let run: Value = serde_json::from_str(&response.body).unwrap();
        let run_id = run["run"]["runId"].as_str().unwrap().to_owned();
        let completed = http_post(
            address,
            &format!("/debug/run/all?runId={run_id}"),
            Some("secret"),
        );
        assert_eq!(
            completed.status_line, "HTTP/1.1 200 OK",
            "{}",
            completed.body
        );
        server.shutdown().unwrap();
        run_id
    };
    {
        let mut state = test_state();
        state.application.debug = Some(Arc::new(HttpTestDebugPort {
            sandbox: crate::debug_http_service::DebugHttpService::with_journal(None, &path)
                .unwrap(),
        }));
        let server = start_test_http_server(&mut state, "secret");
        let address = server.local_addr();
        let tasks = http_get(address, "/debug/tasks", Some("secret"));
        assert_eq!(tasks.status_line, "HTTP/1.1 200 OK", "{}", tasks.body);
        let tasks: Value = serde_json::from_str(&tasks.body).unwrap();
        assert_eq!(tasks["tasks"][0]["id"], "restart-task");
        let runs = http_get(address, "/debug/runs", Some("secret"));
        let runs: Value = serde_json::from_str(&runs.body).unwrap();
        assert_eq!(runs["runs"][0]["runId"], run_id);
        let status = http_get(
            address,
            &format!("/debug/run/status?runId={run_id}"),
            Some("secret"),
        );
        let status: Value = serde_json::from_str(&status.body).unwrap();
        assert_eq!(status["run"]["status"], "passed");
        assert_eq!(status["task"]["version"], 1);
        let evidence = http_get(
            address,
            &format!("/debug/run/evidence?runId={run_id}"),
            Some("secret"),
        );
        let evidence: Value = serde_json::from_str(&evidence.body).unwrap();
        assert!(
            evidence["evidence"][0]["imagePngBase64"]
                .as_str()
                .is_some_and(|png| !png.is_empty())
        );
        let replay = http_post(
            address,
            &format!("/debug/run/replay?runId={run_id}"),
            Some("secret"),
        );
        assert_eq!(replay.status_line, "HTTP/1.1 200 OK", "{}", replay.body);
        let replay: Value = serde_json::from_str(&replay.body).unwrap();
        assert_eq!(replay["run"]["taskVersion"], 1);
        assert_ne!(replay["run"]["runId"], run_id);
        server.shutdown().unwrap();
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn api_identity_mapping_changes_display_fields_without_changing_track_metadata() {
    use crate::features::identity::{IdentityConfig, IdentityMapping, IdentityRole};

    let identity = IdentityAccess::new(IdentityConfig {
        mappings: vec![IdentityMapping {
            remark: "游戏备注".to_string(),
            id: Uuid::from_u128(1),
            role: IdentityRole::Friend,
            real_nickname: String::new(),
            display_name: "显示昵称".to_string(),
            remark_from_chatbridge: false,
            accounts: Vec::new(),
        }],
    });
    let mut value = json!({
        "requester": "游戏备注",
        "queue": [{"friendUsername": "游戏备注", "requester": "游戏备注"}],
        "turtleSoup": {
            "starter": "游戏备注",
            "participants": ["游戏备注", "未映射用户"],
            "recentJudgments": [{"player": "游戏备注"}]
        },
        "undercover": {"players": [{"name": "游戏备注"}]},
        "message": "游戏备注已加入队列",
        "logs": ["游戏备注发起点歌"],
        "status": "游戏备注",
        "result": "{\"requester\":\"游戏备注\",\"track\":{\"metadata\":{\"title\":\"游戏备注\"}}}",
        "track": {"metadata": {"title": "游戏备注", "artists": ["游戏备注"]}},
        "id": "游戏备注"
    });
    map_api_identity_json(&mut value, &identity);

    assert_eq!(value["requester"], "显示昵称");
    assert_eq!(value["queue"][0]["friendUsername"], "显示昵称");
    assert_eq!(value["queue"][0]["requester"], "显示昵称");
    assert_eq!(value["turtleSoup"]["starter"], "显示昵称");
    assert_eq!(value["turtleSoup"]["participants"][0], "显示昵称");
    assert_eq!(value["turtleSoup"]["participants"][1], "未映射用户");
    assert_eq!(
        value["turtleSoup"]["recentJudgments"][0]["player"],
        "显示昵称"
    );
    assert_eq!(value["undercover"]["players"][0]["name"], "显示昵称");
    assert_eq!(value["message"], "显示昵称已加入队列");
    assert_eq!(value["logs"][0], "显示昵称发起点歌");
    assert_eq!(value["status"], "游戏备注");
    let result: Value = serde_json::from_str(value["result"].as_str().unwrap()).unwrap();
    assert_eq!(result["requester"], "显示昵称");
    assert_eq!(result["track"]["metadata"]["title"], "游戏备注");
    assert_eq!(value["track"]["metadata"]["title"], "游戏备注");
    assert_eq!(value["track"]["metadata"]["artists"][0], "游戏备注");
    assert_eq!(value["id"], "游戏备注");
}

fn custom_workflow_service_from_config_parts(
    config: &CustomWorkflowConfig,
    timing: &TimingConfig,
    ocr: &OcrConfig,
) -> CustomWorkflowService {
    CustomWorkflowService::new(
        config.clone(),
        WorkflowDefaults {
            default_timeout_ms: timing.workflow.default_timeout_ms,
            default_poll_ms: timing.workflow.default_poll_ms,
            default_step_wait_ms: timing.workflow.default_step_wait_ms,
            decision_timeout_ms: timing.decision.timeout_ms,
            decision_poll_ms: timing.decision.poll_ms,
            after_activate_ms: timing.input.after_activate_ms,
            clipboard_hold_ms: timing.input.text_ms,
            stability_mean_threshold: ocr.change_mean_threshold,
            stability_changed_ratio_threshold: ocr.change_pixel_threshold,
        },
    )
}

#[derive(Clone, Debug)]
struct RecordedFormalTask {
    id: u64,
    kind: RecordedFormalTaskKind,
    queued: bool,
    running: bool,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
enum RecordedFormalTaskKind {
    Command(Box<PendingCommand>),
    Startup(StartupTask),
    ConsoleChat { text: String, prefix: String },
    ListenerMode(ChatListenerMode),
    ClearIdleExit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RecordedMutation {
    PlaybackPush(Box<QueueItem>),
    PlaybackRemove(QueueRemoval),
    PlaybackClear,
    HallPatch(HallStatePatch),
    TurtleSoupStart(Option<String>),
    TurtleSoupEnd,
    TurtleSoupAppend {
        title: String,
        surface: String,
        bottom: String,
        adjudication_notes: String,
        enabled: bool,
    },
    ChatListenerModeRequest(ChatListenerMode),
    ChatListenerModeCancel(ChatListenerMode),
}

struct RecordingHttpState {
    next_id: u64,
    next_queue_id: u64,
    formal_tasks: Vec<RecordedFormalTask>,
    diagnostic_tasks: HashMap<u64, DiagnosticTaskSnapshot>,
    diagnostic_requests: Vec<(u64, WebToolRequest)>,
    cancellation_requests: Vec<u64>,
    decisions: Vec<(u64, DecisionAction)>,
    mutations: Vec<RecordedMutation>,
    queue: Vec<QueueItem>,
    playback: PlaybackRuntimeState,
    hall: HallRuntimeState,
    leaderboard: Vec<SongRequestLeaderboardEntry>,
    leaderboard_queries: Vec<(Option<u64>, usize)>,
    leaderboard_error: bool,
    hall_screenshot_requests: usize,
    hall_screenshot_error: bool,
    listener_enqueue_error: bool,
    startup_enqueue_error: bool,
    turtle_soup: TurtleSoupSnapshot,
    turtle_soup_submissions: Vec<TurtleSoupSubmission>,
    undercover: UndercoverSnapshot,
    number_bomb: NumberBombSnapshot,
    idiom_chain: IdiomChainSnapshot,
    card_game: CardGameSnapshot,
    listener: ChatListenerState,
}

impl RecordingHttpState {
    fn new() -> Self {
        Self {
            next_id: 1,
            next_queue_id: 1,
            formal_tasks: Vec::new(),
            diagnostic_tasks: HashMap::new(),
            diagnostic_requests: Vec::new(),
            cancellation_requests: Vec::new(),
            decisions: Vec::new(),
            mutations: Vec::new(),
            queue: Vec::new(),
            playback: PlaybackRuntimeState::default(),
            hall: HallRuntimeState::default(),
            leaderboard: Vec::new(),
            leaderboard_queries: Vec::new(),
            leaderboard_error: false,
            hall_screenshot_requests: 0,
            hall_screenshot_error: false,
            listener_enqueue_error: false,
            startup_enqueue_error: false,
            turtle_soup: TurtleSoupSnapshot::default(),
            turtle_soup_submissions: Vec::new(),
            undercover: UndercoverSnapshot::default(),
            number_bomb: NumberBombSnapshot::default(),
            idiom_chain: IdiomChainSnapshot::default(),
            card_game: CardGameSnapshot::default(),
            listener: ChatListenerState::new(),
        }
    }

    fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }
}

struct RecordingHttpPort {
    state: Mutex<RecordingHttpState>,
}

impl RecordingHttpPort {
    fn new() -> Self {
        Self {
            state: Mutex::new(RecordingHttpState::new()),
        }
    }

    fn enqueue_kind(&self, kind: RecordedFormalTaskKind) -> Result<FormalTaskEnqueueOutcome> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?;
        let id = state.allocate_id();
        let position = state.formal_tasks.iter().filter(|task| task.queued).count() + 1;
        state.formal_tasks.push(RecordedFormalTask {
            id,
            kind,
            queued: true,
            running: false,
        });
        Ok(FormalTaskEnqueueOutcome::Queued(FormalTaskReceipt {
            task_id: id,
            position,
        }))
    }

    fn formal_tasks(&self) -> Vec<RecordedFormalTask> {
        self.state
            .lock()
            .expect("recording port")
            .formal_tasks
            .clone()
    }

    fn mutations(&self) -> Vec<RecordedMutation> {
        self.state.lock().expect("recording port").mutations.clone()
    }

    fn diagnostic_requests(&self) -> Vec<(u64, WebToolRequest)> {
        self.state
            .lock()
            .expect("recording port")
            .diagnostic_requests
            .clone()
    }

    fn decisions(&self) -> Vec<(u64, DecisionAction)> {
        self.state.lock().expect("recording port").decisions.clone()
    }

    fn cancellation_requests(&self) -> Vec<u64> {
        self.state
            .lock()
            .expect("recording port")
            .cancellation_requests
            .clone()
    }

    fn mark_started(&self, id: u64) {
        let mut state = self.state.lock().expect("recording port");
        let task = state
            .formal_tasks
            .iter_mut()
            .find(|task| task.id == id)
            .expect("recorded task");
        task.queued = false;
        task.running = true;
    }

    fn hall_screenshot_requests(&self) -> usize {
        self.state
            .lock()
            .expect("recording port")
            .hall_screenshot_requests
    }

    fn fail_hall_screenshot(&self) {
        self.state
            .lock()
            .expect("recording port")
            .hall_screenshot_error = true;
    }

    fn fail_listener_enqueue(&self) {
        self.state
            .lock()
            .expect("recording port")
            .listener_enqueue_error = true;
    }

    fn fail_startup_enqueue(&self) {
        self.state
            .lock()
            .expect("recording port")
            .startup_enqueue_error = true;
    }
}

impl HttpTaskPort for RecordingHttpPort {
    /// 与真实端口一致：复用 QueueItem 统一去重策略（含结构化/待解析交叉形态）。
    fn playback_queue_contains(&self, item: QueueItem) -> Result<bool> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?;
        Ok(state
            .queue
            .iter()
            .any(|existing| existing.duplicates_with(&item)))
    }

    fn apply_mutation(&self, intent: BusinessMutationIntent) -> Result<BusinessMutationOutcome> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?;
        Ok(match intent {
            BusinessMutationIntent::Administration(
                AdministrationMutationIntent::RequestChatListenerMode(mode),
            ) => {
                state
                    .mutations
                    .push(RecordedMutation::ChatListenerModeRequest(mode));
                let queued = state.listener.request_mode(mode);
                BusinessMutationOutcome::Administration(
                    AdministrationMutationOutcome::ChatListenerModeRequested {
                        queued,
                        snapshot: state.listener.snapshot(),
                    },
                )
            }
            BusinessMutationIntent::Administration(
                AdministrationMutationIntent::CancelChatListenerModeRequest(mode),
            ) => {
                state
                    .mutations
                    .push(RecordedMutation::ChatListenerModeCancel(mode));
                state.listener.cancel_mode_request(mode);
                BusinessMutationOutcome::Administration(
                    AdministrationMutationOutcome::ChatListenerModeRequestCancelled,
                )
            }
            BusinessMutationIntent::Playback(PlaybackMutationIntent::Push(mut item)) => {
                if item.id == 0 {
                    item.id = state.next_queue_id;
                    state.next_queue_id = state.next_queue_id.wrapping_add(1).max(1);
                }
                state
                    .mutations
                    .push(RecordedMutation::PlaybackPush(item.clone()));
                state.queue.push(*item);
                BusinessMutationOutcome::Playback(PlaybackMutationOutcome::Pushed(
                    crate::features::playback::QueuePushOutcome {
                        accepted: true,
                        size: state.queue.len(),
                        duplicate: false,
                    },
                ))
            }
            BusinessMutationIntent::Playback(PlaybackMutationIntent::Remove(removal)) => {
                state
                    .mutations
                    .push(RecordedMutation::PlaybackRemove(removal));
                let index = match removal {
                    QueueRemoval::Id(id) => state.queue.iter().position(|item| item.id == id),
                    QueueRemoval::Index(index) => {
                        Some(index).filter(|index| *index < state.queue.len())
                    }
                    QueueRemoval::Front => (!state.queue.is_empty()).then_some(0),
                };
                let removed = match index {
                    Some(index) => {
                        let item = state.queue.remove(index);
                        QueueRemoveOutcome::Removed {
                            index,
                            item: Box::new(item),
                            size: state.queue.len(),
                        }
                    }
                    None => match removal {
                        QueueRemoval::Id(_) => QueueRemoveOutcome::MissingId,
                        QueueRemoval::Index(_) => QueueRemoveOutcome::InvalidIndex,
                        QueueRemoval::Front => QueueRemoveOutcome::Empty,
                    },
                };
                BusinessMutationOutcome::Playback(PlaybackMutationOutcome::Removed(removed))
            }
            BusinessMutationIntent::Playback(PlaybackMutationIntent::Clear) => {
                state.mutations.push(RecordedMutation::PlaybackClear);
                state.queue.clear();
                BusinessMutationOutcome::Playback(PlaybackMutationOutcome::Cleared)
            }
            BusinessMutationIntent::Playback(PlaybackMutationIntent::RemovePoolTrack(_key)) => {
                state.mutations.push(RecordedMutation::PlaybackClear);
                BusinessMutationOutcome::Playback(PlaybackMutationOutcome::PoolTrackRemoved(false))
            }
            BusinessMutationIntent::Hall(HallMutationIntent::PatchState(patch)) => {
                state
                    .mutations
                    .push(RecordedMutation::HallPatch(patch.clone()));
                if let Some(value) = patch.remaining_minutes {
                    state.hall.remaining_minutes = value;
                }
                if let Some(value) = patch.remaining_updated_at {
                    state.hall.remaining_updated_at = value;
                }
                if let Some(value) = patch.expiring_warning_sent {
                    state.hall.expiring_warning_sent = value;
                }
                BusinessMutationOutcome::Hall(HallMutationOutcome::StatePatched)
            }
            BusinessMutationIntent::TurtleSoup(TurtleSoupMutationIntent::Start { puzzle_id }) => {
                state
                    .mutations
                    .push(RecordedMutation::TurtleSoupStart(puzzle_id));
                state.turtle_soup.enabled = true;
                BusinessMutationOutcome::TurtleSoup(Box::new(TurtleSoupMutationOutcome::Started(
                    state.turtle_soup.clone(),
                )))
            }
            BusinessMutationIntent::TurtleSoup(TurtleSoupMutationIntent::End) => {
                state.mutations.push(RecordedMutation::TurtleSoupEnd);
                let ended = state.turtle_soup.enabled;
                state.turtle_soup = TurtleSoupSnapshot::default();
                BusinessMutationOutcome::TurtleSoup(Box::new(TurtleSoupMutationOutcome::Ended {
                    ended,
                    snapshot: state.turtle_soup.clone(),
                }))
            }
            BusinessMutationIntent::TurtleSoup(TurtleSoupMutationIntent::AppendPuzzle(
                submission,
            )) => {
                state.mutations.push(RecordedMutation::TurtleSoupAppend {
                    title: submission.title.clone(),
                    surface: submission.surface.clone(),
                    bottom: submission.bottom.clone(),
                    adjudication_notes: submission.adjudication_notes.clone(),
                    enabled: submission.enabled,
                });
                state.turtle_soup_submissions.push(submission);
                let position = state.turtle_soup_submissions.len();
                BusinessMutationOutcome::TurtleSoup(Box::new(
                    TurtleSoupMutationOutcome::PuzzleAppended(TurtleSoupAppendReceipt {
                        id: format!("soup-{position:04}"),
                        position,
                        total: position,
                    }),
                ))
            }
        })
    }

    fn enqueue_command(&self, pending: PendingCommand) -> Result<FormalTaskEnqueueOutcome> {
        {
            let state = self
                .state
                .lock()
                .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?;
            if state.formal_tasks.iter().any(|task| {
                task.queued
                    && matches!(
                        &task.kind,
                        RecordedFormalTaskKind::Command(command)
                            if command.lock_key == pending.lock_key
                    )
            }) {
                return Ok(FormalTaskEnqueueOutcome::Duplicate);
            }
        }
        self.enqueue_kind(RecordedFormalTaskKind::Command(Box::new(pending)))
    }

    fn enqueue_startup(&self, task: StartupTask) -> Result<FormalTaskEnqueueOutcome> {
        // 注入点：fail_startup_enqueue 时只拒绝「进入千星」任务，模拟多任务入队部分失败。
        let fail = {
            let state = self
                .state
                .lock()
                .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?;
            state.startup_enqueue_error
                && task
                    == StartupTask::new(
                        StartupTaskKind::EnterWonderland,
                        StartupSource::REMOTE_CONSOLE,
                    )
        };
        if fail {
            return Err(anyhow!("startup enqueue failed"));
        }
        self.enqueue_kind(RecordedFormalTaskKind::Startup(task))
    }

    fn enqueue_console_chat(
        &self,
        text: String,
        prefix: String,
    ) -> Result<FormalTaskEnqueueOutcome> {
        self.enqueue_kind(RecordedFormalTaskKind::ConsoleChat { text, prefix })
    }

    fn enqueue_listener_mode(&self, target: ChatListenerMode) -> Result<FormalTaskEnqueueOutcome> {
        if self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .listener_enqueue_error
        {
            return Err(anyhow!("listener enqueue failed"));
        }
        self.enqueue_kind(RecordedFormalTaskKind::ListenerMode(target))
    }

    fn enqueue_clear_idle_exit(&self) -> Result<FormalTaskEnqueueOutcome> {
        self.enqueue_kind(RecordedFormalTaskKind::ClearIdleExit)
    }

    fn enqueue_diagnostic(&self, request: WebToolRequest) -> Result<DiagnosticTaskSnapshot> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?;
        let id = state.allocate_id();
        let snapshot = DiagnosticTaskSnapshot {
            id,
            label: request.label(),
            status: "queued".to_string(),
            result: None,
        };
        state.diagnostic_requests.push((id, request));
        state.diagnostic_tasks.insert(id, snapshot.clone());
        Ok(snapshot)
    }

    fn cancel_task(&self, task_id: u64) -> Result<FormalTaskCancelOutcome> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?;
        state.cancellation_requests.push(task_id);
        let Some(task) = state
            .formal_tasks
            .iter_mut()
            .find(|task| task.id == task_id)
        else {
            return Ok(FormalTaskCancelOutcome::NotFound);
        };
        if task.running {
            return Ok(FormalTaskCancelOutcome::CancellationRequested);
        }
        if !task.queued {
            return Ok(FormalTaskCancelOutcome::AlreadyFinished);
        }
        task.queued = false;
        Ok(FormalTaskCancelOutcome::CanceledBeforeStart)
    }

    fn submit_decision(&self, id: u64, action: DecisionAction) -> Result<()> {
        self.state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .decisions
            .push((id, action));
        Ok(())
    }
}

impl HttpQueryPort for RecordingHttpPort {
    fn turtle_soup_snapshot(&self) -> Result<TurtleSoupSnapshot> {
        Ok(self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .turtle_soup
            .clone())
    }

    fn card_game_snapshot(&self) -> Result<CardGameSnapshot> {
        Ok(self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .card_game
            .clone())
    }

    fn idiom_chain_snapshot(&self) -> Result<IdiomChainSnapshot> {
        Ok(self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .idiom_chain
            .clone())
    }

    fn number_bomb_snapshot(&self) -> Result<NumberBombSnapshot> {
        Ok(self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .number_bomb
            .clone())
    }

    fn undercover_snapshot(&self) -> Result<UndercoverSnapshot> {
        Ok(self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .undercover
            .clone())
    }

    fn diagnostic_task_snapshot(&self, id: u64) -> Result<Option<DiagnosticTaskSnapshot>> {
        Ok(self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .diagnostic_tasks
            .get(&id)
            .cloned())
    }

    fn playback_queue_snapshot(&self) -> Result<Vec<QueueItem>> {
        Ok(self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .queue
            .clone())
    }

    fn playback_state_snapshot(&self) -> Result<PlaybackRuntimeState> {
        Ok(self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .playback
            .clone())
    }

    fn hall_state_snapshot(&self) -> Result<HallRuntimeState> {
        Ok(self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?
            .hall
            .clone())
    }

    fn song_request_leaderboard(
        &self,
        since_ms: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SongRequestLeaderboardEntry>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?;
        state.leaderboard_queries.push((since_ms, limit));
        if state.leaderboard_error {
            return Err(anyhow!("leaderboard query failed"));
        }
        Ok(state.leaderboard.iter().take(limit).cloned().collect())
    }
}

impl HttpHallPort for RecordingHttpPort {
    fn capture_hall_screenshot(&self) -> Result<Arc<DynamicImage>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("recording HTTP port lock poisoned"))?;
        state.hall_screenshot_requests += 1;
        if state.hall_screenshot_error {
            return Err(anyhow!("目标游戏窗口不可用"));
        }
        Ok(Arc::new(DynamicImage::new_rgb8(2, 2)))
    }
}

/// 播放器端口替身：**逐条显式实现** `HttpPlayerPort` 的每一个方法。
///
/// 端口本身不再提供"静默成功"的默认实现，所以这里的每个方法都必须回答
/// "这次调用到底做了什么"；路由测试才能据此断言参数真的转发到了播放器，
/// 而不是被一个默认实现悄悄吞掉。
///
/// 记录字段全部用 `Arc<Mutex<_>>`：`Clone` 出来的副本共享同一份记录，
/// 于是"把端口交给面板"和"事后断言调用"可以是两个句柄、同一份事实。
#[derive(Clone)]
struct HttpTestPlayerPort {
    fail: bool,
    status: PlayerStatus,
    play_mode: Arc<Mutex<u8>>,
    /// 播放位置跳转最后一次收到的秒数；`None` 表示从未被调用。
    seeked_position: Arc<Mutex<Option<f64>>>,
    /// 被清零统计 / 被删除磁盘缓存的曲目，按调用顺序记录。
    reset_keys: Arc<Mutex<Vec<TrackKey>>>,
    invalidated_keys: Arc<Mutex<Vec<TrackKey>>>,
}

impl HttpTestPlayerPort {
    fn successful() -> Self {
        Self {
            fail: false,
            play_mode: Arc::new(Mutex::new(0)),
            seeked_position: Arc::new(Mutex::new(None)),
            reset_keys: Arc::new(Mutex::new(Vec::new())),
            invalidated_keys: Arc::new(Mutex::new(Vec::new())),
            status: PlayerStatus {
                status: String::new(),
                current_uri: String::new(),
                name: String::new(),
                singer: String::new(),
                album_name: String::new(),
                lyric_line_text: String::new(),
                duration: 0.0,
                progress: 0.0,
                playback_rate: 1.0,
                volume: 0,
                requester: String::new(),
                ..PlayerStatus::default()
            },
        }
    }

    fn failing() -> Self {
        Self {
            fail: true,
            ..Self::successful()
        }
    }

    fn with_status(status: PlayerStatus) -> Self {
        Self {
            status,
            ..Self::successful()
        }
    }

    /// 最后一次跳转到的秒数（未被调用时为 `None`）。
    fn seeked_position(&self) -> Option<f64> {
        *self.seeked_position.lock().expect("seeked position")
    }

    /// 被要求清零统计的曲目（按调用顺序）。
    fn reset_keys(&self) -> Vec<TrackKey> {
        self.reset_keys.lock().expect("reset keys").clone()
    }

    /// 被要求删除磁盘缓存的曲目（按调用顺序）。
    fn invalidated_keys(&self) -> Vec<TrackKey> {
        self.invalidated_keys
            .lock()
            .expect("invalidated keys")
            .clone()
    }

    fn fail_if_requested(&self) -> std::result::Result<(), HttpPlayerSearchError> {
        if self.fail {
            Err(HttpPlayerSearchError::new("backend failed"))
        } else {
            Ok(())
        }
    }
}

impl HttpPlayerPort for HttpTestPlayerPort {
    fn status(&self) -> Result<crate::features::playback::PlayerStatus> {
        Ok(self.status.clone())
    }

    fn play_mode(&self) -> Result<u8> {
        Ok(*self.play_mode.lock().expect("play mode"))
    }

    fn set_play_mode(&self, mode: u8) -> Result<()> {
        *self.play_mode.lock().expect("play mode") = mode;
        Ok(())
    }

    fn cache_stats(
        &self,
        keys: &[TrackKey],
    ) -> Result<(Option<AudioCacheStats>, Vec<AudioCacheTrackStatus>)> {
        Ok((
            Some(AudioCacheStats {
                enabled: true,
                directory: "deps/cache/audio".to_string(),
                complete_entries: 3,
                complete_bytes: 1024,
                max_bytes: 2048,
                active_downloads: 1,
                lyrics_entries: 2,
                lyrics_bytes: 128,
                play_count: 12,
                requested_play_count: 9,
                pool_play_count: 3,
                cache_hit_count: 8,
                failure_count: 2,
            }),
            keys.iter()
                .map(|key| AudioCacheTrackStatus {
                    source: key.provider.to_string(),
                    id: key.id.clone(),
                    cached: true,
                    bytes: Some(512),
                    play_count: 4,
                    requested_play_count: 3,
                    pool_play_count: 1,
                    cache_hit_count: 3,
                    failure_count: 1,
                    last_played_at_ms: Some(1_700_000_100_000),
                    last_failure_code: Some("decode_failure".to_string()),
                })
                .collect(),
        ))
    }

    fn cached_tracks(
        &self,
        offset: usize,
        limit: usize,
        _sort: miliastra_playback::CacheTrackSortKey,
        _ascending: bool,
    ) -> Result<CachedTrackPage> {
        // 模拟两条已知曲目与一条未知孤儿（无身份信息）的混合分页数据。
        let tracks = vec![
            CachedTrackInfo {
                hash: "hash-known-a".to_string(),
                source: Some("qqmusic".to_string()),
                id: Some("song-a".to_string()),
                title: Some("晴天".to_string()),
                artists: Some(vec!["周杰伦".to_string()]),
                album: Some("叶惠美".to_string()),
                duration_ms: Some(269_000),
                bytes: 8_388_608,
                complete: true,
                cached_at_ms: 1_700_000_000_000,
                last_used_at_ms: 1_700_000_100_000,
                play_count: 5,
                requested_play_count: 4,
                pool_play_count: 1,
                cache_hit_count: 3,
                failure_count: 1,
                last_played_at_ms: Some(1_700_000_090_000),
                last_failure_code: Some("decode_failure".to_string()),
                downloaded_at_ms: Some(1_700_000_000_000),
            },
            CachedTrackInfo {
                hash: "hash-known-b".to_string(),
                source: Some("netease".to_string()),
                id: Some("song-b".to_string()),
                title: Some("夜曲".to_string()),
                artists: Some(vec!["周杰伦".to_string()]),
                album: None,
                duration_ms: None,
                bytes: 4_194_304,
                complete: true,
                cached_at_ms: 1_700_000_200_000,
                last_used_at_ms: 1_700_000_300_000,
                play_count: 2,
                requested_play_count: 1,
                pool_play_count: 1,
                cache_hit_count: 1,
                failure_count: 0,
                last_played_at_ms: Some(1_700_000_290_000),
                last_failure_code: None,
                downloaded_at_ms: Some(1_700_000_200_000),
            },
            CachedTrackInfo {
                hash: "hash-orphan".to_string(),
                source: None,
                id: None,
                title: None,
                artists: None,
                album: None,
                duration_ms: None,
                bytes: 1_048_576,
                complete: true,
                cached_at_ms: 1_700_000_400_000,
                last_used_at_ms: 1_700_000_400_000,
                play_count: 0,
                requested_play_count: 0,
                pool_play_count: 0,
                cache_hit_count: 0,
                failure_count: 0,
                last_played_at_ms: None,
                last_failure_code: None,
                downloaded_at_ms: None,
            },
        ];
        Ok(CachedTrackPage {
            total: tracks.len(),
            offset,
            limit,
            tracks: tracks.into_iter().skip(offset).take(limit).collect(),
        })
    }

    fn reset_track_statistics(&self, key: &TrackKey) -> Result<bool> {
        self.reset_keys
            .lock()
            .expect("reset keys")
            .push(key.clone());
        Ok(true)
    }

    fn invalidate_track_cache(&self, key: &TrackKey) -> Result<bool> {
        self.invalidated_keys
            .lock()
            .expect("invalidated keys")
            .push(key.clone());
        Ok(true)
    }

    fn seek(&self, position_seconds: f64) -> Result<()> {
        *self.seeked_position.lock().expect("seeked position") = Some(position_seconds);
        Ok(())
    }

    fn search_text(
        &self,
        keyword: &str,
        source: &str,
    ) -> std::result::Result<String, HttpPlayerSearchError> {
        self.fail_if_requested()?;
        Ok(format!("raw search: {keyword} [{source}]"))
    }

    fn search_candidates(
        &self,
        keyword: &str,
        source: &str,
    ) -> std::result::Result<Vec<SearchCandidate>, HttpPlayerSearchError> {
        self.fail_if_requested()?;
        Ok(vec![test_candidate(
            &format!("{keyword} result"),
            &format!("miliastra://track/{source}/1"),
        )])
    }
}

#[derive(Default)]
struct HttpTestLoginPort {
    active: Mutex<Option<LoginSession>>,
}

impl HttpLoginPort for HttpTestLoginPort {
    fn providers(&self) -> Result<Vec<HttpProviderView>, HttpLoginError> {
        Ok(ProviderId::ALL
            .into_iter()
            .map(|provider| {
                let status = miliastra_playback::CredentialStatus::empty(provider.as_str());
                HttpProviderView {
                    provider,
                    configured: status.configured,
                    fields: status
                        .fields
                        .into_iter()
                        .map(|(name, present)| (name.to_owned(), present))
                        .collect(),
                    refresh_supported: status.refresh_supported,
                    manual_refresh_supported: status.manual_refresh_supported,
                    refresh_ready: status.refresh_ready,
                    refresh_state: status.refresh_state,
                    last_refresh_at_ms: status.last_refresh_at_ms,
                    next_refresh_check_at_ms: status.next_refresh_check_at_ms,
                    last_refresh_error: status.last_refresh_error,
                    needs_reauth: status.needs_reauth,
                    needs_reauth_reason: status.needs_reauth_reason.clone(),
                }
            })
            .collect())
    }

    fn status(&self) -> HttpLoginStatus {
        let active = self.active.lock().unwrap().clone();
        let qr_code = active.as_ref().map(|_| HttpLoginQrCodeView {
            image_data_url: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==".to_owned(),
            received_at_ms: 1_700_000_000_000,
        });
        HttpLoginStatus {
            active: active.is_some(),
            session_id: active.as_ref().map(|session| session.session_id),
            provider: active.map(|session| session.provider),
            qr_code,
            last_error: None,
        }
    }

    fn start(&self, provider: ProviderId) -> Result<LoginSession, HttpLoginError> {
        let mut active = self.active.lock().unwrap();
        if active.is_some() {
            return Err(HttpLoginError {
                code: "login_in_progress".to_owned(),
                message: "已有登录任务正在进行".to_owned(),
            });
        }
        let session = LoginSession {
            session_id: Uuid::new_v4(),
            provider,
        };
        *active = Some(session.clone());
        Ok(session)
    }

    fn cancel(&self, session_id: Uuid) -> Result<(), HttpLoginError> {
        let mut active = self.active.lock().unwrap();
        if active.as_ref().map(|session| session.session_id) != Some(session_id) {
            return Err(HttpLoginError {
                code: "login_session_invalid".to_owned(),
                message: "登录会话无效".to_owned(),
            });
        }
        *active = None;
        Ok(())
    }

    fn logout(
        &self,
        provider: ProviderId,
    ) -> Result<miliastra_playback::CredentialStatus, HttpLoginError> {
        Ok(miliastra_playback::CredentialStatus::empty(
            provider.as_str(),
        ))
    }

    fn refresh(
        &self,
        provider: ProviderId,
    ) -> Result<miliastra_playback::CredentialStatus, HttpLoginError> {
        Ok(miliastra_playback::CredentialStatus::empty(
            provider.as_str(),
        ))
    }

    fn kugou_status(&self) -> Result<KugouAccountStatus, HttpLoginError> {
        Ok(KugouAccountStatus {
            logged_in: true,
            user_id: Some("123".to_owned()),
            nickname: Some("测试账号".to_owned()),
            vip: true,
            vip_type: Some("年费".to_owned()),
            vip_expire_at_ms: Some(1_735_689_600_000),
            listen_report_available: true,
        })
    }

    fn account_status(
        &self,
        provider: ProviderId,
    ) -> Result<Option<miliastra_playback::ProviderAccountStatus>, HttpLoginError> {
        if matches!(provider, ProviderId::Kugou | ProviderId::Netease) {
            return Ok(Some(miliastra_playback::ProviderAccountStatus {
                provider: provider.to_string(),
                logged_in: true,
                user_id: Some("123".to_owned()),
                ..miliastra_playback::ProviderAccountStatus::default()
            }));
        }
        Ok(None)
    }

    fn refresh_account_status(
        &self,
        provider: ProviderId,
    ) -> Result<Option<miliastra_playback::ProviderAccountStatus>, HttpLoginError> {
        if provider == ProviderId::Kugou {
            return Ok(Some(miliastra_playback::ProviderAccountStatus {
                provider: "kugou".to_owned(),
                logged_in: true,
                user_id: Some("123".to_owned()),
                ..miliastra_playback::ProviderAccountStatus::default()
            }));
        }
        Ok(None)
    }

    fn kugou_claim_vip(&self) -> Result<KugouListenReport, HttpLoginError> {
        Ok(KugouListenReport {
            accepted: true,
            vip_days: 30,
            message: "领取成功".to_owned(),
        })
    }

    fn kugou_upgrade_vip(&self) -> Result<KugouListenReport, HttpLoginError> {
        Ok(KugouListenReport {
            accepted: true,
            vip_days: 7,
            message: "升级成功".to_owned(),
        })
    }

    // 手机登录相关的替身：真实实现会发短信/登录，测试替身一律返回可预测值，
    // 绝不触网。
    fn kugou_send_phone_login_code(
        &self,
        _mobile: &str,
    ) -> Result<miliastra_playback::KugouPhoneCodeSent, HttpLoginError> {
        Ok(miliastra_playback::KugouPhoneCodeSent {
            mobile_masked: "13*****0".to_owned(),
            next_send_at_ms: 1_700_000_060_000,
        })
    }

    fn kugou_phone_login(
        &self,
        _mobile: &str,
        _code: &str,
    ) -> Result<miliastra_playback::CredentialStatus, HttpLoginError> {
        Ok(miliastra_playback::CredentialStatus::empty("kugou"))
    }
}

/// AI 点歌端口替身：只回答三次模型问答，不碰记忆。
struct HttpTestAiMusicPort;

impl HttpAiMusicPort for HttpTestAiMusicPort {
    fn recognize(&self, _query: &[(String, String)]) -> Result<String> {
        Ok("test recognition".to_string())
    }

    fn match_song(&self, _query: &[(String, String)]) -> Result<String> {
        Ok("test match".to_string())
    }

    fn pick(&self, _query: &[(String, String)]) -> Result<String> {
        Ok("test pick".to_string())
    }
}

/// AI 聊天记忆端口替身：只回答记忆库查询/删改与装配预览，不碰点歌。
///
/// `chat_preview` 也显式实现：端口不再提供"未装配"的默认实现，
/// 测试必须自己给出一个合法的预览正文，否则无法断言路由行为。
struct HttpTestAiMemoryPort;

impl HttpAiMemoryPort for HttpTestAiMemoryPort {
    fn memory_actors(&self) -> Result<String> {
        Ok(r#"{"actors":[]}"#.to_string())
    }

    fn memory_actor(&self, _actor: &str) -> Result<String> {
        Ok(r#"{"facts":[],"summary":null,"turns":[]}"#.to_string())
    }

    fn memory_hall(&self) -> Result<String> {
        Ok(r#"{"summary":null,"lines":[],"count":0,"tokens":0}"#.to_string())
    }

    fn forget_actor(&self, _actor: &str) -> Result<String> {
        Ok(r#"{"ok":true,"removed":false}"#.to_string())
    }

    fn delete_fact(&self, _actor: &str, _fact: &str) -> Result<String> {
        Ok(r#"{"ok":true,"removed":false}"#.to_string())
    }

    fn forget_hall(&self) -> Result<String> {
        Ok(r#"{"ok":true,"removed":0}"#.to_string())
    }

    fn rebuild_facts(&self, actor: &str) -> Result<String> {
        Ok(format!(r#"{{"ok":true,"actor":"{actor}","facts":0}}"#))
    }

    fn chat_preview(
        &self,
        _config: &crate::config::AppConfig,
        asker: &str,
        question: &str,
    ) -> Result<String> {
        Ok(serde_json::json!({ "asker": asker, "question": question }).to_string())
    }
}

struct HttpTestState {
    state: HttpSharedState,
    recording: Arc<RecordingHttpPort>,
    /// 配置中心临时数据库根目录；Drop 时清理。
    config_root: Option<PathBuf>,
}

impl Drop for HttpTestState {
    fn drop(&mut self) {
        if let Some(root) = self.config_root.take() {
            let _ = fs::remove_dir_all(root);
        }
    }
}

impl Deref for HttpTestState {
    type Target = HttpSharedState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for HttpTestState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

struct TestHttpResponse {
    status_line: String,
    headers: HashMap<String, String>,
    body: String,
}

fn start_test_http_server(state: &mut HttpTestState, access_token: &str) -> HttpServer {
    state.config.http.host = "127.0.0.1".to_string();
    state.config.http.port = 0;
    state.config.http.access_token = access_token.to_string();
    start(state.state.clone()).expect("start HTTP server")
}

fn http_get(address: SocketAddr, target: &str, access_token: Option<&str>) -> TestHttpResponse {
    http_request(address, "GET", target, access_token)
}

fn http_post(address: SocketAddr, target: &str, access_token: Option<&str>) -> TestHttpResponse {
    http_request(address, "POST", target, access_token)
}

fn http_post_json(
    address: SocketAddr,
    target: &str,
    body: &str,
    access_token: Option<&str>,
) -> TestHttpResponse {
    http_request_with_body(address, "POST", target, access_token, body)
}

fn http_request(
    address: SocketAddr,
    method: &str,
    target: &str,
    access_token: Option<&str>,
) -> TestHttpResponse {
    http_request_with_body(address, method, target, access_token, "")
}

fn http_request_with_body(
    address: SocketAddr,
    method: &str,
    target: &str,
    access_token: Option<&str>,
    body: &str,
) -> TestHttpResponse {
    let mut stream = TcpStream::connect(address).expect("connect to HTTP server");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    let token_header = access_token
        .map(|token| format!("X-Miliastra-Token: {token}\r\n"))
        .unwrap_or_default();
    let content_type = if body.is_empty() {
        String::new()
    } else {
        "Content-Type: application/json\r\n".to_string()
    };
    let request = format!(
        "{method} {target} HTTP/1.1\r\nHost: localhost\r\n{token_header}{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .expect("write HTTP request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read HTTP response");
    let (head, body) = raw.split_once("\r\n\r\n").expect("HTTP response head");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("HTTP status line").to_string();
    let headers = lines
        .map(|line| line.split_once(':').expect("HTTP response header"))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    TestHttpResponse {
        status_line,
        headers,
        body: body.to_string(),
    }
}

#[test]
fn owned_http_server_serves_and_stops_on_an_ephemeral_port() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();
    let response = http_get(address, "/", None);

    assert_eq!(response.status_line, "HTTP/1.1 200 OK");
    server.shutdown().expect("shutdown HTTP server");
    assert!(TcpStream::connect(address).is_err());
}

#[test]
fn screenshot_rejects_an_invalidated_frame_cache() {
    let state = test_state();
    {
        let mut cache = state.latest_frame.lock().expect("frame cache");
        cache.store(Arc::new(image::DynamicImage::new_rgb8(2, 2)));
        cache.invalidate();
    }
    let request = Request {
        method: "GET".to_string(),
        path: "/screenshot".to_string(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: Vec::new(),
    };

    let error = match screenshot_response(&request, &state) {
        Ok(_) => panic!("invalidated frame must not be served"),
        Err(error) => error,
    };
    assert_eq!(error.status, 503);
}

#[test]
fn hall_screenshot_triggers_detection_and_serves_captured_frame() {
    let state = test_state();
    let request = Request {
        method: "GET".to_string(),
        path: "/hall-screenshot".to_string(),
        query: vec![("quality".to_string(), "88".to_string())],
        headers: HeaderMap::new(),
        body: Vec::new(),
    };

    let response = hall_screenshot_response(&request, &state).expect("hall screenshot");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[CONTENT_TYPE], "image/jpeg");
    assert_eq!(state.recording.hall_screenshot_requests(), 1);
}

#[test]
fn hall_screenshot_maps_detection_failure_to_service_unavailable() {
    let state = test_state();
    state.recording.fail_hall_screenshot();
    let request = Request {
        method: "GET".to_string(),
        path: "/hall-screenshot".to_string(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: Vec::new(),
    };

    let error = hall_screenshot_response(&request, &state.state).unwrap_err();

    assert_eq!(error.status, 503);
}

#[test]
fn hall_screenshot_rejects_invalid_quality_before_touching_the_game() {
    let state = test_state();
    let request = Request {
        method: "GET".to_string(),
        path: "/hall-screenshot".to_string(),
        query: vec![("quality".to_string(), "39".to_string())],
        headers: HeaderMap::new(),
        body: Vec::new(),
    };

    let error = hall_screenshot_response(&request, &state.state).unwrap_err();

    assert_eq!(error.status, 400);
    assert_eq!(state.recording.hall_screenshot_requests(), 0);
}

#[test]
fn search_routes_preserve_their_contract_over_real_http() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();

    let text = http_get(address, "/search?keyword=song&source=netease", None);
    assert_eq!(text.status_line, "HTTP/1.1 200 OK");
    assert_eq!(
        text.headers.get("content-type").map(String::as_str),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(text.body, "raw search: song [netease]");

    let candidates = http_get(
        address,
        "/search/candidates?keyword=song&source=netease",
        None,
    );
    assert_eq!(candidates.status_line, "HTTP/1.1 200 OK");
    assert_eq!(
        candidates.headers.get("content-type").map(String::as_str),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&candidates.body).expect("candidate JSON"),
        json!([{
            "trackRef": {"key": {"provider": "netease", "id": "1"}},
            "metadata": {
                "title": "song result",
                "artists": ["测试歌手"],
                "durationMs": 180000
            },
            "eligibility": "unknown",
            "text": "song result",
        }])
    );

    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn native_player_and_login_routes_use_structured_json_without_secrets() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();

    let providers = http_get(address, "/player/providers", None);
    assert_eq!(providers.status_line, "HTTP/1.1 200 OK");
    let providers: Value = serde_json::from_str(&providers.body).expect("providers JSON");
    assert_eq!(providers.as_array().map(Vec::len), Some(4));
    assert_eq!(providers[0]["configured"], false);
    assert!(providers[0].get("cookies").is_none());

    let track = json!({
        "trackRef": {
            "key": {"provider": "netease", "id": "123"},
            "resolverLocator": "netease:v1:123"
        },
        "metadata": {
            "title": "结构化歌曲",
            "artists": ["测试歌手"],
            "album": "测试专辑",
            "durationMs": 180000
        },
        "requester": "Alice"
    });
    let played = http_post_json(address, "/player/play-track", &track.to_string(), None);
    assert_eq!(played.status_line, "HTTP/1.1 200 OK");
    let played: Value = serde_json::from_str(&played.body).expect("play response JSON");
    assert_eq!(played["currentUri"], "miliastra://track/netease/123");
    assert_eq!(played["queued"], true);
    assert_eq!(played["size"], 1);
    let queue = state
        .application
        .queries
        .playback_queue_snapshot()
        .expect("playback queue snapshot");
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].keyword, "结构化歌曲");
    assert_eq!(queue[0].source, "netease");
    assert_eq!(queue[0].requester, "Alice");
    assert!(!queue[0].dedup_bypass);
    assert_eq!(
        queue[0]
            .track
            .as_ref()
            .map(|track| track.track_ref.key.to_string())
            .as_deref(),
        Some("miliastra://track/netease/123")
    );

    let mismatch = json!({
        "trackRef": {
            "key": {"provider": "netease", "id": "123"},
            "resolverLocator": "qqmusic:v2:123:media123"
        },
        "metadata": {"title": "坏曲目", "artists": []}
    });
    let mismatch = http_post_json(address, "/player/play-track", &mismatch.to_string(), None);
    assert_eq!(mismatch.status_line, "HTTP/1.1 400 Bad Request");
    assert!(mismatch.body.contains("resolverLocator"));
    assert_eq!(
        state
            .application
            .queries
            .playback_queue_snapshot()
            .unwrap()
            .len(),
        1
    );

    let empty_kugou_locator = json!({
        "trackRef": {
            "key": {"provider": "kugou", "id": "ABCDEF0123456789"},
            "resolverLocator": "kugou:ABCDEF0123456789::314159"
        },
        "metadata": {"title": "空专辑歌曲", "artists": []}
    });
    let empty_kugou_locator = http_post_json(
        address,
        "/player/play-track",
        &empty_kugou_locator.to_string(),
        None,
    );
    assert_eq!(empty_kugou_locator.status_line, "HTTP/1.1 200 OK");
    assert_eq!(
        state
            .application
            .queries
            .playback_queue_snapshot()
            .unwrap()
            .len(),
        2
    );

    let malformed_kugou_locator = json!({
        "trackRef": {
            "key": {"provider": "kugou", "id": "ABCDEF0123456789"},
            "resolverLocator": "kugou:ABCDEF0123456789:pending:314159"
        },
        "metadata": {"title": "坏曲目", "artists": []}
    });
    let malformed_kugou_locator = http_post_json(
        address,
        "/player/play-track",
        &malformed_kugou_locator.to_string(),
        None,
    );
    assert_eq!(
        malformed_kugou_locator.status_line,
        "HTTP/1.1 400 Bad Request"
    );
    assert!(malformed_kugou_locator.body.contains("resolverLocator"));
    assert_eq!(
        state
            .application
            .queries
            .playback_queue_snapshot()
            .unwrap()
            .len(),
        2
    );

    let unsupported_version = json!({
        "trackRef": {
            "key": {"provider": "netease", "id": "123"},
            "resolverLocator": "netease:v2:123"
        },
        "metadata": {"title": "坏曲目", "artists": []}
    });
    let unsupported_version = http_post_json(
        address,
        "/player/play-track",
        &unsupported_version.to_string(),
        None,
    );
    assert_eq!(unsupported_version.status_line, "HTTP/1.1 400 Bad Request");
    assert!(unsupported_version.body.contains("resolverLocator"));
    assert_eq!(
        state
            .application
            .queries
            .playback_queue_snapshot()
            .unwrap()
            .len(),
        2
    );

    let session = http_post_json(
        address,
        "/player/login/start",
        r#"{"provider":"qqmusic"}"#,
        None,
    );
    assert_eq!(session.status_line, "HTTP/1.1 200 OK");
    let session: Value = serde_json::from_str(&session.body).expect("login response JSON");
    let session_id = session["sessionId"].as_str().expect("session id");
    let status = http_get(address, "/player/login/status", None);
    let status: Value = serde_json::from_str(&status.body).expect("login status JSON");
    assert_eq!(status["active"], true);
    assert_eq!(status["provider"], "qqmusic");
    let cancel = http_post_json(
        address,
        "/player/login/cancel",
        &json!({"sessionId": session_id}).to_string(),
        None,
    );
    assert_eq!(cancel.status_line, "HTTP/1.1 200 OK");
    let status = http_get(address, "/player/login/status", None);
    let status: Value = serde_json::from_str(&status.body).expect("inactive login status JSON");
    assert_eq!(status["active"], false);

    let refresh = http_post_json(address, "/player/login/refresh?provider=kugou", "{}", None);
    assert_eq!(refresh.status_line, "HTTP/1.1 200 OK");
    let refresh: Value = serde_json::from_str(&refresh.body).expect("refresh JSON");
    assert_eq!(refresh["provider"], "kugou");

    let kugou_status = http_get(address, "/player/kugou/status", None);
    assert_eq!(kugou_status.status_line, "HTTP/1.1 200 OK");
    let kugou_status: Value = serde_json::from_str(&kugou_status.body).expect("Kugou status JSON");
    assert_eq!(kugou_status["loggedIn"], true);
    assert_eq!(kugou_status["userId"], "123");
    assert_eq!(kugou_status["vip"], true);
    assert!(kugou_status.get("token").is_none());

    let account_status = http_get(address, "/player/account/status?provider=kugou", None);
    assert_eq!(account_status.status_line, "HTTP/1.1 200 OK");
    let account_status: Value =
        serde_json::from_str(&account_status.body).expect("account status JSON");
    assert_eq!(account_status["provider"], "kugou");

    for target in ["/player/account/status", "/player/account/status?provider="] {
        let account_status = http_get(address, target, None);
        assert_eq!(account_status.status_line, "HTTP/1.1 200 OK");
        let account_status: Value =
            serde_json::from_str(&account_status.body).expect("default account status JSON");
        assert_eq!(account_status["provider"], "netease");
    }

    let account_refresh = http_post_json(
        address,
        "/player/account/refresh?provider=kugou",
        "{}",
        None,
    );
    assert_eq!(account_refresh.status_line, "HTTP/1.1 200 OK");
    let account_refresh: Value =
        serde_json::from_str(&account_refresh.body).expect("account refresh JSON");
    assert_eq!(account_refresh["provider"], "kugou");
    assert_eq!(account_refresh["loggedIn"], true);

    let account_refresh = http_post_json(
        address,
        "/player/account/refresh?provider=%20kugou%20",
        "{}",
        None,
    );
    assert_eq!(account_refresh.status_line, "HTTP/1.1 200 OK");

    let report = http_post_json(address, "/player/kugou/claim-vip", "{}", None);
    assert_eq!(report.status_line, "HTTP/1.1 200 OK");
    let report: Value = serde_json::from_str(&report.body).expect("Kugou claim JSON");
    assert_eq!(report["accepted"], true);
    assert_eq!(report["vipDays"], 30);

    let upgrade = http_post_json(address, "/player/kugou/upgrade-vip", "{}", None);
    assert_eq!(upgrade.status_line, "HTTP/1.1 200 OK");
    let upgrade: Value = serde_json::from_str(&upgrade.body).expect("Kugou upgrade JSON");
    assert_eq!(upgrade["accepted"], true);
    assert_eq!(upgrade["vipDays"], 7);

    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn login_status_transports_qr_without_caching_or_recording_it() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();
    let session = http_post_json(
        address,
        "/player/login/start",
        r#"{"provider":"kugou"}"#,
        None,
    );
    let session: Value = serde_json::from_str(&session.body).expect("login session JSON");

    let status = http_get(address, "/player/login/status", None);

    assert_eq!(status.status_line, "HTTP/1.1 200 OK");
    assert_eq!(
        status.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    let body: Value = serde_json::from_str(&status.body).expect("login status JSON");
    assert_eq!(body["provider"], "kugou");
    assert!(
        body["qrCode"]["imageDataUrl"]
            .as_str()
            .is_some_and(|value| value.starts_with("data:image/png;base64,"))
    );
    assert!(
        state.history.lock().unwrap().iter().all(|item| {
            item.command != "/player/login/status" && !item.result.contains("iVBOR")
        })
    );

    let cancel = http_post_json(
        address,
        "/player/login/cancel",
        &json!({"sessionId": session["sessionId"]}).to_string(),
        None,
    );
    assert_eq!(cancel.status_line, "HTTP/1.1 200 OK");
    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn login_status_transports_qr_for_every_provider() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();

    for provider in ["qqmusic", "netease", "bilibili", "kugou"] {
        let session = http_post_json(
            address,
            "/player/login/start",
            &json!({"provider": provider}).to_string(),
            None,
        );
        assert_eq!(session.status_line, "HTTP/1.1 200 OK", "{provider} start");
        let session: Value = serde_json::from_str(&session.body).expect("login session JSON");

        let status = http_get(address, "/player/login/status", None);
        assert_eq!(status.status_line, "HTTP/1.1 200 OK", "{provider} status");
        let status: Value = serde_json::from_str(&status.body).expect("login status JSON");
        assert_eq!(status["provider"], provider);
        assert!(
            status["qrCode"]["imageDataUrl"]
                .as_str()
                .is_some_and(|value| value.starts_with("data:image/png;base64,"))
        );

        let cancel = http_post_json(
            address,
            "/player/login/cancel",
            &json!({"sessionId": session["sessionId"]}).to_string(),
            None,
        );
        assert_eq!(cancel.status_line, "HTTP/1.1 200 OK", "{provider} cancel");
    }

    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn native_play_track_rejects_unknown_fields() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let body = json!({
        "trackRef": {"key": {"provider": "qqmusic", "id": "1"}},
        "metadata": {"title": "歌曲", "artists": []},
        "credential": "must not be accepted"
    });
    let response = http_post_json(
        server.local_addr(),
        "/player/play-track",
        &body.to_string(),
        None,
    );
    assert_eq!(response.status_line, "HTTP/1.1 400 Bad Request");
    assert!(
        state
            .application
            .queries
            .playback_queue_snapshot()
            .unwrap()
            .is_empty()
    );
    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn search_route_requires_the_configured_token_over_real_http() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "secret");

    let response = http_get(
        server.local_addr(),
        "/search?keyword=song&source=netease",
        None,
    );

    assert_eq!(response.status_line, "HTTP/1.1 401 Unauthorized");
    assert_eq!(
        response
            .headers
            .get("x-miliastra-auth-error")
            .map(String::as_str),
        Some("access_token")
    );
    assert_eq!(
        response.headers.get("content-type").map(String::as_str),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(response.body, "错误: 需要有效的 Web 访问令牌");
    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn search_backend_failure_keeps_the_http_error_contract() {
    let mut state = test_state_with_player_port(HttpTestPlayerPort::failing());
    let server = start_test_http_server(&mut state, "");

    let response = http_get(
        server.local_addr(),
        "/search?keyword=song&source=netease",
        None,
    );

    assert_eq!(response.status_line, "HTTP/1.1 500 Internal Server Error");
    assert_eq!(
        response.headers.get("content-type").map(String::as_str),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(response.body, "错误: backend failed");
    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn chat_send_requires_post() {
    assert!(is_mutating_route("/chat/send"));
}

#[test]
fn playback_mode_allows_get_reads_and_requires_post_for_changes() {
    let mut state = test_state_with_player_port(HttpTestPlayerPort::successful());
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();

    let current = http_get(address, "/playback/mode", None);
    assert_eq!(current.status_line, "HTTP/1.1 200 OK");
    let value: Value = serde_json::from_str(&current.body).expect("current mode JSON");
    assert_eq!(value["mode"], "sequential");

    let rejected = http_get(address, "/playback/mode?mode=shuffle", None);
    assert_eq!(rejected.status_line, "HTTP/1.1 405 Method Not Allowed");
    let current = http_get(address, "/playback/mode", None);
    let value: Value = serde_json::from_str(&current.body).expect("unchanged mode JSON");
    assert_eq!(value["mode"], "sequential");

    let changed = http_post(address, "/playback/mode?mode=repeat_one", None);
    assert_eq!(changed.status_line, "HTTP/1.1 200 OK");
    let current = http_get(address, "/playback/mode", None);
    let value: Value = serde_json::from_str(&current.body).expect("updated mode JSON");
    assert_eq!(value["mode"], "repeat_one");

    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn idle_reload_waits_for_http_operations_but_not_status_polling() {
    assert!(request_blocks_idle_reload("/config/save"));
    assert!(request_blocks_idle_reload("/player/login/start"));
    assert!(request_blocks_idle_reload("/hall-screenshot"));
    assert!(request_blocks_idle_reload("/search"));
    assert!(request_blocks_idle_reload("/search/candidates"));
    assert!(!request_blocks_idle_reload("/monitor"));
    assert!(!request_blocks_idle_reload("/status"));
}

#[test]
fn reload_draining_rejects_new_blocking_requests_without_leaking_the_counter() {
    let state = test_state();
    assert!(try_begin_reload_blocking_request(&state).is_some());
    assert_eq!(state.active_reload_blockers.load(Ordering::SeqCst), 0);

    state.reload_draining.store(true, Ordering::SeqCst);
    assert!(try_begin_reload_blocking_request(&state).is_none());
    assert_eq!(state.active_reload_blockers.load(Ordering::SeqCst), 0);
}

#[test]
fn turtle_soup_routes_have_expected_methods_and_monitor_snapshot() {
    assert!(!is_mutating_route("/turtle-soup"));
    assert!(is_json_route("/turtle-soup"));
    for route in ["/turtle-soup/start", "/turtle-soup/end"] {
        assert!(is_mutating_route(route));
        assert!(is_json_route(route));
    }
    assert!(is_mutating_route("/turtle-soup/questions"));
    assert!(is_json_route("/turtle-soup/questions"));

    let state = test_state();
    let monitor: Value = serde_json::from_str(&monitor_json(&state).unwrap()).unwrap();
    assert_eq!(monitor["turtleSoup"]["enabled"], false);
    assert_eq!(monitor["turtleSoup"]["phase"], "idle");
}

#[test]
fn undercover_routes_are_redacted_json_and_controls_require_post() {
    assert!(!is_mutating_route("/undercover"));
    assert!(is_json_route("/undercover"));
    for route in ["/undercover/start", "/undercover/end"] {
        assert!(is_mutating_route(route));
        assert!(is_json_route(route));
    }

    let state = test_state();
    let monitor: Value = serde_json::from_str(&monitor_json(&state).unwrap()).unwrap();
    assert_eq!(monitor["undercover"]["enabled"], false);
    assert_eq!(monitor["undercover"]["phase"], "idle");
    assert!(monitor["undercover"].get("words").is_none());
    assert!(monitor["undercover"].get("roles").is_none());
}

#[test]
fn custom_workflow_routes_keep_their_list_and_enqueue_contracts() {
    let mut state = test_state();
    state.config.custom_workflows = serde_norway::from_str(
        r#"
enabled: true
default_threshold: 0.9
wait_template_absent_stable_default: true
max_hold_key_seconds: 10
templates: {}
workflows:
  - enabled: true
    name: example
    commands: ["入口", "别名"]
    allow_args: true
    message_types: [blue]
    confirm_before_run: false
    confirm_message: ""
    confirm_message_types: [blue]
    confirm_timeout_ms: null
    confirm_poll_ms: null
    steps:
      - type: press_key
        key: F
    success_message: ""
"#,
    )
    .expect("custom workflow config");
    let default_config: AppConfig =
        serde_norway::from_str(crate::config::bundled_config_yaml()).expect("default config");
    state.application.commands = Arc::new(ApplicationHttpCommandFacade::new(
        state.recording.clone(),
        custom_workflow_service_from_config_parts(
            &state.config.custom_workflows,
            &state.config.timing,
            &default_config.ocr,
        ),
    ));

    let listed: Value =
        serde_json::from_str(&operator_workflows_route(&[], &state).unwrap()).unwrap();
    assert_eq!(listed[0]["name"], "example");
    assert_eq!(listed[0]["commands"], json!(["入口", "别名"]));
    assert_eq!(listed[0]["allowArgs"], true);
    assert_eq!(listed[0]["confirmBeforeRun"], false);

    let response: Value = serde_json::from_str(
        &operator_workflow_run_route(
            &[
                ("name".to_string(), "example".to_string()),
                ("args".to_string(), "5".to_string()),
            ],
            &state,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["queued"], true);
    assert_eq!(response["duplicate"], false);
    assert_eq!(response["position"], 1);
    assert_eq!(response["command"], "入口 5");
    assert!(response["taskId"].as_u64().is_some());
    let tasks = state.recording.formal_tasks();
    assert_eq!(tasks.len(), 1);
    assert!(matches!(
        tasks[0].kind,
        RecordedFormalTaskKind::Command(ref pending)
            if pending.routed.raw == "入口 5"
                && matches!(
                    pending.routed.command,
                    ModuleCommand::CustomWorkflow(ref command)
                        if command.workflow == "example" && command.args == "5"
                )
    ));
}

#[test]
fn turtle_soup_question_submission_appends_in_request_order() {
    let state = test_state();
    let first = r#"{"title":"第一题","surface":"第一面","bottom":"第一底"}"#;
    let second =
        r#"{"title":"第二题","surface":"第二面","bottom":"第二底","adjudicationNotes":"备注"}"#;

    let first: Value = serde_json::from_str(
        &turtle_soup_questions_route(first.as_bytes(), &state).expect("first submission"),
    )
    .expect("first receipt");
    let second: Value = serde_json::from_str(
        &turtle_soup_questions_route(second.as_bytes(), &state).expect("second submission"),
    )
    .expect("second receipt");

    assert_eq!(first["id"], "soup-0001");
    assert_eq!(first["position"], 1);
    assert_eq!(second["id"], "soup-0002");
    assert_eq!(second["position"], 2);
}

#[test]
fn turtle_soup_question_submission_rejects_invalid_json() {
    let state = test_state();
    let error = turtle_soup_questions_route(r#"{"title":"缺少内容"}"#.as_bytes(), &state)
        .expect_err("invalid submission");

    assert_eq!(error.status, 400);
    assert!(state.recording.mutations().is_empty());
}

#[test]
fn web_tool_routes_are_queued_json_post_routes() {
    for route in [
        "/tools/ocr",
        "/tools/scan-chat",
        "/tools/ui-state",
        "/tools/hall-name",
        "/tools/template",
        "/tools/click",
        "/tools/key",
        "/tools/chat-change-samples",
        "/tools/panel-benchmark",
        "/tools/capture-benchmark",
        "/tools/ocr-backends",
        "/tools/ai-preview",
    ] {
        assert!(is_mutating_route(route), "{route} should require POST");
        assert!(is_json_route(route), "{route} should return JSON");
    }
    assert!(!is_mutating_route("/tools/task"));
    assert!(is_json_route("/tools/task"));
    let tools_page = include_str!("../../../../web/src/pages/ToolsPage.vue");
    assert!(tools_page.contains("高级控制"));
}

#[test]
fn capture_benchmark_route_bounds_rounds_and_queues_read_only_request() {
    let state = test_state();
    let body = tool_capture_api_benchmark_route(&[("rounds".into(), "5".into())], &state)
        .expect("benchmark route succeeds");
    let ticket: Value = serde_json::from_str(&body).expect("tool ticket");
    assert_eq!(ticket["status"], "queued");
    let requests = state.recording.diagnostic_requests();
    assert!(matches!(
        requests[0].1,
        WebToolRequest::CaptureApiBenchmark { rounds: 5 }
    ));

    let error = tool_capture_api_benchmark_route(&[("rounds".into(), "6".into())], &state)
        .expect_err("too many rounds rejected");
    assert_eq!(error.status, 400);
    assert_eq!(state.recording.diagnostic_requests().len(), 1);
}

#[test]
fn web_tools_wait_outside_the_formal_pending_queue() {
    let state = test_state();
    let body = tool_ui_state_route(&[], &state).expect("tool route succeeds");
    let ticket: Value = serde_json::from_str(&body).expect("tool ticket");
    let id = ticket["id"].as_u64().expect("tool id");

    assert_eq!(ticket["status"], "queued");
    assert!(state.recording.formal_tasks().is_empty());
    let requests = state.recording.diagnostic_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, id);
    assert!(matches!(requests[0].1, WebToolRequest::UiState));
    assert_eq!(
        state
            .application
            .queries
            .diagnostic_task_snapshot(id)
            .expect("tool snapshot")
            .expect("queued tool")
            .label,
        "UI 状态检测"
    );
}

#[test]
fn web_tool_ocr_rejects_malformed_rect_as_client_error() {
    let state = test_state();
    let error = tool_ocr_route(&[("rect".to_string(), "invalid".to_string())], &state)
        .expect_err("invalid rect rejected");

    assert_eq!(error.status, 400);
    assert!(error.message.contains("rect参数无效"));
}

#[test]
fn web_tool_ocr_rejects_rects_clamped_to_empty_without_enqueueing() {
    let state = test_state();
    for rect in ["1920,0,1,1", "0,1080,1,1", "2147483647,2147483647,1,1"] {
        let error = tool_ocr_route(&[("rect".to_string(), rect.to_string())], &state)
            .expect_err("outside rect rejected");
        assert_eq!(error.status, 400);
        assert!(error.message.contains("rect参数无效"));
    }
    assert!(state.recording.diagnostic_requests().is_empty());
}

#[test]
fn web_tool_templates_expose_configured_fixed_regions() {
    let state = test_state();
    let body = tool_templates_route(&[], &state).expect("template list");
    let templates: Vec<Value> = serde_json::from_str(&body).expect("template list json");
    let marker_threshold = state.config.templates.marker_threshold;
    let expected = [
        (
            "blue-marker",
            state.config.screen.chat_rect,
            marker_threshold,
        ),
        (
            "yellow-marker",
            state.config.screen.chat_rect,
            marker_threshold,
        ),
        (
            "pink-marker",
            state.config.screen.chat_rect,
            marker_threshold,
        ),
        (
            "secondary-back",
            state.config.screen.secondary_back_rect,
            marker_threshold,
        ),
        (
            "secondary-hall",
            state.config.screen.secondary_hall_rect,
            marker_threshold,
        ),
        (
            "world-wish",
            state.config.screen.world_wish_rect,
            marker_threshold,
        ),
        (
            "invite-view-star",
            state.config.invite.view_star_region,
            marker_threshold,
        ),
        (
            "invite-goto-hall",
            state.config.invite.goto_hall_region,
            marker_threshold,
        ),
        (
            "invite-enter-hall",
            state.config.invite.enter_hall_region,
            marker_threshold,
        ),
        (
            "friend-panel",
            state.config.moderation.friend_panel_region,
            marker_threshold,
        ),
        (
            "friend-search-panel",
            state.config.moderation.search_panel_region,
            marker_threshold,
        ),
        (
            "friend-more-settings",
            state.config.moderation.more_settings_region,
            marker_threshold,
        ),
        (
            "friend-block-chat",
            state.config.moderation.block_chat_region,
            marker_threshold,
        ),
        (
            "friend-blacklist",
            state.config.moderation.blacklist_region,
            marker_threshold,
        ),
        (
            "confirm-button",
            state.config.moderation.confirm_button_region,
            marker_threshold,
        ),
        (
            "paimon-menu",
            state.config.startup.main_ui_region,
            state.config.startup.template_threshold,
        ),
        (
            "wonderland-map-star",
            state.config.startup.wonderland_map_star_region,
            state.config.startup.template_threshold,
        ),
    ];
    for (name, region, threshold) in expected {
        let template = templates
            .iter()
            .find(|template| template["name"] == name)
            .unwrap_or_else(|| panic!("missing template {name}"));
        assert_eq!(
            template["region"],
            serde_json::to_value(region).expect("template region json"),
            "template region mismatch: {name}"
        );
        let actual_threshold = template["threshold"].as_f64().expect("template threshold") as f32;
        assert!(
            (actual_threshold - threshold).abs() < f32::EPSILON,
            "template threshold mismatch: {name}"
        );
    }
    let tools_page = include_str!("../../../../web/src/pages/ToolsPage.vue");
    assert!(tools_page.contains("读取配置区域"));
}

#[test]
fn remote_http_api_requires_token_when_configured() {
    let mut config: AppConfig =
        serde_norway::from_str(crate::config::bundled_config_yaml()).expect("default config");
    config.http.host = "0.0.0.0".to_string();
    config.http.access_token = "secret".to_string();
    let request = Request {
        method: "GET".to_string(),
        path: "/monitor".to_string(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: Vec::new(),
    };

    assert!(requires_access_token(&config.http, &request.path));
    assert!(!has_valid_access_token(&request, &config.http.access_token));
    assert!(!requires_access_token(&config.http, "/"));
}

/// 发短信是最敏感的动作：两个手机登录端点必须落在需要令牌的通道内，
/// 且必须是 mutating（POST）路由，不能通过 GET 触发。
#[test]
fn kugou_phone_login_endpoints_require_auth_and_post() {
    let mut config: AppConfig =
        serde_norway::from_str(crate::config::bundled_config_yaml()).expect("default config");
    config.http.access_token = "secret".to_string();
    for path in ["/player/kugou/phone/code", "/player/kugou/phone/login"] {
        assert!(
            requires_access_token(&config.http, path),
            "{path} 必须要求访问令牌"
        );
        assert!(is_mutating_route(path), "{path} 必须是 mutating 路由");
        // 只有注册成 BodyRouteSpec，enforce_method 才会要求 POST。
        assert!(body_route_spec(path).is_some(), "{path} 必须是 POST 路由");
    }
}

#[test]
fn status_route_includes_requester_for_the_matching_active_song() {
    let status = PlayerStatus {
        status: "playing".to_string(),
        current_track: Some(test_track("miliastra://track/qqmusic/1", "晴天 - 周杰伦")),
        current_uri: "miliastra://track/qqmusic/1".to_string(),
        name: "晴天".to_string(),
        ..PlayerStatus::default()
    };
    let state = test_state_with_player_port(HttpTestPlayerPort::with_status(status));
    state
        .recording
        .state
        .lock()
        .expect("recording state")
        .playback
        .active_request = Some(ActivePlaybackRequest {
        track: Some(test_track("miliastra://track/qqmusic/1", "晴天 - 周杰伦")),
        requester: "Alice".to_string(),
        ..ActivePlaybackRequest::default()
    });

    let value: Value = serde_json::from_str(&status_route(&[], &state).expect("status route"))
        .expect("status JSON");
    assert_eq!(value["requester"], "Alice");
}

#[test]
fn playback_insights_returns_history_and_cache_status() {
    let state = test_state_with_player_port(HttpTestPlayerPort::successful());
    state
        .recording
        .state
        .lock()
        .expect("recording state")
        .playback
        .previous_requests = vec![ActivePlaybackRequest {
        keyword: "晴天 - 周杰伦".to_string(),
        source: "qqmusic".to_string(),
        title: "晴天".to_string(),
        artist: "周杰伦".to_string(),
        requester: "Alice".to_string(),
        started_at_ms: 1_700_000_000_000,
        track: Some(test_track("miliastra://track/qqmusic/1", "晴天 - 周杰伦")),
        ..ActivePlaybackRequest::default()
    }];

    let value: Value = serde_json::from_str(
        &playback_insights_route(&[], &state).expect("playback insights route"),
    )
    .expect("insights JSON");
    assert_eq!(value["history"][0]["title"], "晴天");
    assert_eq!(value["history"][0]["cached"], true);
    assert_eq!(value["history"][0]["cacheBytes"], 512);
    assert_eq!(value["cache"]["completeEntries"], 3);
    assert_eq!(value["cache"]["activeDownloads"], 1);
    assert!(is_json_route("/playback/insights"));
    assert!(!is_mutating_route("/playback/insights"));
}

#[test]
fn playback_statistics_reset_is_controlled_and_preserves_cache_assets() {
    let state = test_state_with_player_port(HttpTestPlayerPort::successful());
    let value: Value = serde_json::from_str(
        &playback_statistics_reset_route(
            &[
                ("provider".to_string(), "qqmusic".to_string()),
                ("id".to_string(), "song-a".to_string()),
            ],
            &state,
        )
        .expect("statistics reset route"),
    )
    .expect("statistics reset JSON");
    assert_eq!(value["ok"], true);
    assert_eq!(value["cachePreserved"], true);
    assert_eq!(value["metadataPreserved"], true);
    assert!(is_json_route("/playback/statistics/reset"));
    assert!(is_mutating_route("/playback/statistics/reset"));

    let error =
        playback_statistics_reset_route(&[("provider".to_string(), "qqmusic".to_string())], &state)
            .expect_err("missing id rejected");
    assert_eq!(error.status, 400);
}

#[test]
fn playback_leaderboard_returns_entries_and_supports_range_params() {
    let state = test_state_with_player_port(HttpTestPlayerPort::successful());
    state
        .recording
        .state
        .lock()
        .expect("recording state")
        .leaderboard = vec![
        SongRequestLeaderboardEntry {
            requester: "Alice".to_string(),
            count: 3,
            last_requested_at_ms: 1_700_000_000_000,
        },
        SongRequestLeaderboardEntry {
            requester: "Bob".to_string(),
            count: 1,
            last_requested_at_ms: 1_700_000_100_000,
        },
    ];

    let value: Value =
        serde_json::from_str(&playback_leaderboard_route(&[], &state).expect("leaderboard route"))
            .expect("leaderboard JSON");
    assert_eq!(value["entries"][0]["requester"], "Alice");
    assert_eq!(value["entries"][0]["count"], 3);
    assert_eq!(
        value["entries"][0]["lastRequestedAtMs"],
        1_700_000_000_000i64
    );
    assert_eq!(value["entries"][1]["requester"], "Bob");
    assert_eq!(value["limit"], 20);
    assert_eq!(value["days"], Value::Null);
    assert!(is_json_route("/playback/leaderboard"));
    assert!(!is_mutating_route("/playback/leaderboard"));

    // days/limit 参数透传并约束上限。
    let value: Value = serde_json::from_str(
        &playback_leaderboard_route(
            &[
                ("days".to_string(), "7".to_string()),
                ("limit".to_string(), "1".to_string()),
            ],
            &state,
        )
        .expect("leaderboard route"),
    )
    .expect("leaderboard JSON");
    assert_eq!(value["days"], 7);
    assert_eq!(value["limit"], 1);
    assert_eq!(value["entries"].as_array().map(Vec::len), Some(1));

    let error = playback_leaderboard_route(&[("days".to_string(), "x".to_string())], &state)
        .expect_err("invalid days rejected");
    assert_eq!(error.status, 400);
    let error = playback_leaderboard_route(&[("limit".to_string(), "x".to_string())], &state)
        .expect_err("invalid limit rejected");
    assert_eq!(error.status, 400);
}

#[test]
fn playback_leaderboard_validates_boundaries_and_passes_time_window() {
    let state = test_state();
    for value in ["0", "", " 0 "] {
        let body = playback_leaderboard_route(&[("days".into(), value.into())], &state).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["days"],
            Value::Null
        );
        assert_eq!(
            state
                .recording
                .state
                .lock()
                .unwrap()
                .leaderboard_queries
                .last(),
            Some(&(None, 20))
        );
    }
    for (value, expected) in [("0", 1), ("1000", 100), ("", 20)] {
        let body = playback_leaderboard_route(&[("limit".into(), value.into())], &state).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["limit"],
            expected
        );
    }
    for field in ["days", "limit"] {
        for value in ["-1", "1.5", "184467440737095516160"] {
            assert_eq!(
                playback_leaderboard_route(&[(field.into(), value.into())], &state)
                    .unwrap_err()
                    .status,
                400
            );
        }
    }
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let before = now();
    playback_leaderboard_route(&[("days".into(), "7".into())], &state).unwrap();
    let after = now();
    let since = state
        .recording
        .state
        .lock()
        .unwrap()
        .leaderboard_queries
        .last()
        .unwrap()
        .0
        .unwrap();
    assert!(
        (before.saturating_sub(604_800_000)..=after.saturating_sub(604_800_000)).contains(&since)
    );
}

#[test]
fn playback_leaderboard_maps_display_names_without_merging_people() {
    use crate::features::identity::{IdentityConfig, IdentityMapping, IdentityRole};
    let state = test_state();
    state.live_configs.identity.replace(IdentityConfig {
        mappings: vec![
            IdentityMapping {
                remark: "Alice".into(),
                id: Uuid::from_u128(11),
                role: IdentityRole::Friend,
                real_nickname: String::new(),
                display_name: "同一备注".into(),
                remark_from_chatbridge: false,
                accounts: Vec::new(),
            },
            IdentityMapping {
                remark: "Bob".into(),
                id: Uuid::from_u128(12),
                role: IdentityRole::Friend,
                real_nickname: String::new(),
                display_name: "同一备注".into(),
                remark_from_chatbridge: false,
                accounts: Vec::new(),
            },
        ],
    });
    state.recording.state.lock().unwrap().leaderboard = vec![
        SongRequestLeaderboardEntry {
            requester: "Alice".into(),
            count: 3,
            last_requested_at_ms: 200,
        },
        SongRequestLeaderboardEntry {
            requester: "Bob".into(),
            count: 1,
            last_requested_at_ms: 100,
        },
    ];
    let body = playback_leaderboard_route(&[], &state).unwrap();
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["entries"].as_array().unwrap().len(), 2);
    assert_eq!(value["entries"][0]["requester"], "同一备注");
    assert_eq!(value["entries"][1]["requester"], "同一备注");
    assert_eq!(value["entries"][0]["count"], 3);
    assert_eq!(value["entries"][1]["count"], 1);
    assert_eq!(
        state.recording.state.lock().unwrap().leaderboard[0].requester,
        "Alice"
    );
}

#[test]
fn playback_leaderboard_requires_authentication_and_reports_query_failure() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "leaderboard-secret");
    for token in [None, Some("wrong-token")] {
        let response = http_get(server.local_addr(), "/playback/leaderboard", token);
        assert_eq!(response.status_line, "HTTP/1.1 401 Unauthorized");
    }
    assert!(
        state
            .recording
            .state
            .lock()
            .unwrap()
            .leaderboard_queries
            .is_empty()
    );
    let response = http_get(
        server.local_addr(),
        "/playback/leaderboard?days=0",
        Some("leaderboard-secret"),
    );
    assert_eq!(response.status_line, "HTTP/1.1 200 OK");
    assert_eq!(
        serde_json::from_str::<Value>(&response.body).unwrap()["entries"],
        json!([])
    );
    state.recording.state.lock().unwrap().leaderboard_error = true;
    assert_eq!(
        playback_leaderboard_route(&[], &state).unwrap_err().status,
        500
    );
    server.shutdown().unwrap();
}

#[test]
fn playback_cache_tracks_route_returns_paginated_camel_case_list() {
    let state = test_state_with_player_port(HttpTestPlayerPort::successful());

    let value: Value = serde_json::from_str(
        &playback_cache_tracks_route(
            &[
                ("offset".to_string(), "1".to_string()),
                ("limit".to_string(), "2".to_string()),
            ],
            &state,
        )
        .expect("cache tracks route"),
    )
    .expect("cache tracks JSON");

    assert_eq!(value["total"], 3);
    assert_eq!(value["offset"], 1);
    assert_eq!(value["limit"], 2);
    let tracks = value["tracks"].as_array().expect("tracks array");
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0]["hash"], "hash-known-b");
    assert_eq!(tracks[0]["source"], "netease");
    assert_eq!(tracks[0]["id"], "song-b");
    assert_eq!(tracks[0]["title"], "夜曲");
    assert_eq!(tracks[0]["artists"], json!(["周杰伦"]));
    assert_eq!(tracks[0]["bytes"], 4_194_304);
    assert_eq!(tracks[0]["complete"], true);
    assert_eq!(tracks[0]["cachedAtMs"], 1_700_000_200_000_i64);
    assert_eq!(tracks[0]["lastUsedAtMs"], 1_700_000_300_000_i64);
    // 未知孤儿：身份与元数据字段为 null，前端展示为「未知缓存」。
    let orphan = tracks[1].as_object().expect("orphan object");
    assert_eq!(orphan["hash"], "hash-orphan");
    assert!(orphan["source"].is_null());
    assert!(orphan["id"].is_null());
    assert!(orphan["title"].is_null());
    assert!(orphan["album"].is_null());
    assert!(orphan["durationMs"].is_null());

    // 缺省参数：offset=0、limit=100。
    let default_page: Value = serde_json::from_str(
        &playback_cache_tracks_route(&[], &state).expect("default cache tracks route"),
    )
    .expect("default page JSON");
    assert_eq!(default_page["offset"], 0);
    assert_eq!(default_page["limit"], 100);
    assert_eq!(default_page["tracks"].as_array().map(Vec::len), Some(3));

    assert!(is_json_route("/playback/cache/tracks"));
    assert!(!is_mutating_route("/playback/cache/tracks"));
}

#[test]
fn playback_cache_tracks_route_rejects_invalid_pagination() {
    let state = test_state();

    let error = playback_cache_tracks_route(&[("limit".to_string(), "abc".to_string())], &state)
        .expect_err("non-numeric limit rejected");
    assert_eq!(error.status, 400);
    assert!(error.message.contains("limit"));

    let error = playback_cache_tracks_route(&[("offset".to_string(), "-1".to_string())], &state)
        .expect_err("negative offset rejected");
    assert_eq!(error.status, 400);
    assert!(error.message.contains("offset"));

    let error = playback_cache_tracks_route(&[("limit".to_string(), "0".to_string())], &state)
        .expect_err("zero limit rejected");
    assert_eq!(error.status, 400);
    assert!(error.message.contains("limit"));
}

#[test]
fn playback_cache_tracks_contract_over_real_http_and_clamps_limit() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();

    let page = http_get(address, "/playback/cache/tracks?offset=1&limit=2", None);
    assert_eq!(page.status_line, "HTTP/1.1 200 OK");
    assert_eq!(
        page.headers.get("content-type").map(String::as_str),
        Some("application/json; charset=utf-8")
    );
    let value: Value = serde_json::from_str(&page.body).expect("page JSON");
    assert_eq!(value["total"], 3);
    assert_eq!(value["offset"], 1);
    assert_eq!(value["limit"], 2);
    assert_eq!(value["tracks"][0]["title"], "夜曲");

    // 超过最大页大小 500 时收敛到 500，不报错。
    let clamped = http_get(address, "/playback/cache/tracks?limit=9999", None);
    assert_eq!(clamped.status_line, "HTTP/1.1 200 OK");
    let value: Value = serde_json::from_str(&clamped.body).expect("clamped page JSON");
    assert_eq!(value["limit"], 500);

    // 非法参数返回 400。
    let invalid = http_get(address, "/playback/cache/tracks?limit=abc", None);
    assert_eq!(invalid.status_line, "HTTP/1.1 400 Bad Request");
    assert!(invalid.body.contains("limit"));

    server.shutdown().expect("shutdown HTTP server");
}

/// `HttpPlayerPort` 没有静默默认实现之后，每条维护型路由都必须真的把参数
/// 送到端口上。这条测试同时锁住三件事：
/// 1. `/playback/seek` 的秒数原样下发；
/// 2. `/playback/statistics/reset` 只清统计、不碰磁盘缓存；
/// 3. `/playback/cache/invalidate` 删的是同一个 `TrackKey`，不是"空 key"。
#[test]
fn playback_maintenance_routes_forward_arguments_to_the_real_port() {
    let port = HttpTestPlayerPort::successful();
    let state = test_state_with_shared_player_port(Arc::new(port.clone()), "test-access-token");

    let seek: Value = serde_json::from_str(
        &playback_seek_route(&[("position".to_string(), "42.5".to_string())], &state)
            .expect("seek route"),
    )
    .expect("seek JSON");
    assert_eq!(seek["ok"], true);
    assert_eq!(port.seeked_position(), Some(42.5));

    let reset: Value = serde_json::from_str(
        &playback_statistics_reset_route(
            &[
                ("provider".to_string(), "qqmusic".to_string()),
                ("id".to_string(), "song-a".to_string()),
            ],
            &state,
        )
        .expect("statistics reset route"),
    )
    .expect("statistics reset JSON");
    assert_eq!(reset["reset"], true);
    assert_eq!(
        port.reset_keys(),
        [TrackKey::new(ProviderId::QqMusic, "song-a").expect("track key")]
    );
    assert!(
        port.invalidated_keys().is_empty(),
        "清零统计不得顺手删磁盘缓存"
    );

    let invalidated: Value = serde_json::from_str(
        &playback_cache_invalidate_route(
            &[
                ("provider".to_string(), "netease".to_string()),
                ("id".to_string(), "123456".to_string()),
            ],
            &state,
        )
        .expect("cache invalidate route"),
    )
    .expect("cache invalidate JSON");
    assert_eq!(invalidated["removed"], true);
    assert_eq!(
        port.invalidated_keys(),
        [TrackKey::new(ProviderId::Netease, "123456").expect("track key")]
    );
}

/// 播放模式读写走的是同一个共享句柄，且越界值被拒绝而不是被静默接收。
///
/// 旧实现在端口层返回 `Ok(0)` / `Ok(())`，写坏值也会"成功"；
/// 现在请求必须真的落到端口上，非法模式必须报错。
#[test]
fn playback_mode_round_trips_through_the_port_and_rejects_unknown_values() {
    let port = HttpTestPlayerPort::successful();
    let state = test_state_with_shared_player_port(Arc::new(port.clone()), "test-access-token");

    let initial: Value =
        serde_json::from_str(&playback_mode_route(&[], &state).expect("mode read"))
            .expect("mode JSON");
    assert_eq!(initial["mode"], "sequential");

    let changed: Value = serde_json::from_str(
        &playback_mode_route(&[("mode".to_string(), "shuffle".to_string())], &state)
            .expect("mode write"),
    )
    .expect("mode write JSON");
    assert_eq!(changed["ok"], true);
    assert_eq!(changed["mode"], "shuffle");
    assert_eq!(*port.play_mode.lock().expect("play mode"), 2);

    let rejected = playback_mode_route(&[("mode".to_string(), "loop".to_string())], &state)
        .expect_err("unknown mode rejected");
    assert_eq!(rejected.status, 400);
    assert_eq!(
        *port.play_mode.lock().expect("play mode"),
        2,
        "被拒绝的写入不能改变共享播放模式"
    );
}

/// AI 点歌与 AI 聊天记忆是两个独立端口：点歌路由只碰 `ai_music`，
/// 记忆路由只碰 `ai_memory`。
///
/// 这条测试的价值不在"返回值对不对"（替身的返回值是常量），而在**接线方向**：
/// 有人把两条链路的端口接反、或者让其中一条少接一个实现时，
/// 对应分支会直接编译失败或在这里拿到错误的那份回答。
#[test]
fn ai_routes_use_the_music_port_and_the_memory_port_separately() {
    let state = test_state();

    for (route, expected) in [
        ("recognize", "test recognition"),
        ("match", "test match"),
        ("pick", "test pick"),
    ] {
        let body = match route {
            "recognize" => ai_recognize_route(&[], &state),
            "match" => ai_match_route(&[], &state),
            _ => ai_pick_route(&[], &state),
        }
        .expect("music route");
        assert_eq!(body, expected, "{route} 必须由点歌端口回答");
    }

    // 记忆侧：四个只读/删改路由都来自记忆端口替身，shape 与生产实现一致。
    let actors: Value =
        serde_json::from_str(&ai_memory_actors_route(&[], &state).expect("actors route"))
            .expect("actors JSON");
    assert_eq!(actors["actors"], json!([]));

    let hall: Value = serde_json::from_str(&ai_memory_hall_route(&[], &state).expect("hall route"))
        .expect("hall JSON");
    assert_eq!(hall["count"], 0);

    let forgotten: Value =
        serde_json::from_str(&ai_memory_forget_hall_route(&[], &state).expect("forget hall route"))
            .expect("forget hall JSON");
    assert_eq!(forgotten["ok"], true);

    // 装配预览现在也是必选方法：替身给出确定的预览正文，路由原样透传。
    let preview_body =
        serde_json::json!({ "asker": "预览玩家", "question": "预览问题" }).to_string();
    let preview: Value = serde_json::from_str(
        &ai_chat_preview_route(preview_body.as_bytes(), &state).expect("preview route"),
    )
    .expect("preview JSON");
    assert_eq!(preview["asker"], "预览玩家");
    assert_eq!(preview["question"], "预览问题");
}

#[test]
fn remote_song_routes_are_queued_json_post_routes() {
    assert!(is_mutating_route("/searchPlay"));
    assert!(is_mutating_route("/ai/search"));
    assert!(is_json_route("/searchPlay"));
    assert!(is_json_route("/ai/search"));
}

#[test]
fn playback_control_routes_are_queued_json_post_routes() {
    for route in ["/play", "/pause", "/skip-next", "/skip-prev", "/volume"] {
        assert!(is_mutating_route(route), "{route} should require POST");
        assert!(is_json_route(route), "{route} should return queued JSON");
    }
}

#[test]
fn startup_routes_are_queued_json_post_routes() {
    assert!(is_mutating_route("/startup/game"));
    assert!(is_mutating_route("/startup/wonderland"));
    assert!(is_mutating_route("/startup/enter-wonderland"));
    assert!(is_json_route("/startup/game"));
    assert!(is_json_route("/startup/wonderland"));
    assert!(is_json_route("/startup/enter-wonderland"));
    let page = include_str!("../../../../web/src/pages/GamePage.vue");
    assert!(page.contains("'/startup/game'"));
    assert!(page.contains("'/startup/wonderland'"));
    assert!(page.contains("'/startup/enter-wonderland'"));
}

/// 面板「@点歌 默认平台」的说明必须写清「只影响搜索平台、不改变权限」。
///
/// 只把 bilibili 从下拉里过滤掉还不够：用户需要知道 @点歌 与 @B站点歌 是
/// **两条不同的权限**，否则会以为「默认平台换成 B站 就等于给 @点歌 调了权限」。
#[test]
fn command_panel_explains_default_song_source_semantics() {
    // 面板拆分后，「默认平台」控件落在 CommandDefaultSource.vue，说明段落在 CommandsPage.vue；
    // 合并扫描两者确保拆分前后契约不变。
    let combined = format!(
        "{}\n{}",
        include_str!("../../../../web/src/pages/CommandsPage.vue"),
        include_str!("../../../../web/src/components/commands/CommandDefaultSource.vue"),
    );
    assert!(
        combined.contains("默认平台只影响 @点歌 走哪个平台的搜索，不改变各平台命令的权限"),
        "面板必须说明默认平台只改搜索平台、不改权限"
    );
    assert!(
        combined.contains("id=\"commandDefaultSongSource\""),
        "说明段落需要稳定 id，避免渲染时被误删"
    );
    // 平台选项必须来自接口 catalog.songPlatforms，不能硬编码。
    assert!(
        combined.contains("songPlatforms"),
        "默认平台选项必须由接口提供"
    );
    assert!(
        !combined.contains("<option value=\"bilibili\""),
        "不能硬编码 B站选项"
    );
}

#[test]
fn queue_add_preserves_keyword_and_defaults_api_requester() {
    let state = test_state();
    queue_add(
        &[
            ("keyword".to_string(), "测试曲 伴奏".to_string()),
            ("source".to_string(), "qqmusic".to_string()),
        ],
        &state,
    )
    .expect("queue add succeeds");

    let queue = state
        .application
        .queries
        .playback_queue_snapshot()
        .expect("playback queue snapshot");
    assert_eq!(queue[0].keyword, "测试曲 伴奏");
    assert_eq!(queue[0].requester, "WEB/API");
    // HTTP 默认不绕过去重。
    assert!(!queue[0].dedup_bypass);
}

#[test]
fn queue_add_rejects_obvious_duplicate_without_bypass() {
    let state = test_state();
    queue_add(
        &[
            ("keyword".to_string(), "晴天".to_string()),
            ("source".to_string(), "netease".to_string()),
        ],
        &state,
    )
    .expect("first queue add succeeds");

    let error = queue_add(
        &[
            ("keyword".to_string(), "晴天".to_string()),
            ("source".to_string(), "netease".to_string()),
        ],
        &state,
    )
    .expect_err("duplicate queue add is rejected");
    assert_eq!(error.status, 409);
    assert!(error.message.contains("队列已有"));

    let queue = state
        .application
        .queries
        .playback_queue_snapshot()
        .expect("playback queue snapshot");
    assert_eq!(queue.len(), 1);
}

#[test]
fn queue_add_cross_detects_structured_track_duplicate() {
    let state = test_state();
    // 先入队结构化曲目（标题“晴天”）。
    let track = test_track("miliastra://track/netease/42", "晴天 - 周杰伦");
    state
        .application
        .commands
        .play_track(crate::interfaces::http::PlayTrackRequest {
            track_ref: track.track_ref,
            metadata: track.metadata,
            requester: String::new(),
        })
        .expect("play track succeeds");

    // 待解析项命中结构化曲目：409，不再直接允许明显重复。
    let error = queue_add(
        &[
            ("keyword".to_string(), "晴天".to_string()),
            ("source".to_string(), "netease".to_string()),
        ],
        &state,
    )
    .expect_err("cross-form duplicate queue add is rejected");
    assert_eq!(error.status, 409);

    let queue = state
        .application
        .queries
        .playback_queue_snapshot()
        .expect("playback queue snapshot");
    assert_eq!(queue.len(), 1);
    assert!(queue[0].track.is_some());
}

#[test]
fn play_track_rejects_duplicate_track_key() {
    let state = test_state();
    let request = || {
        let track = test_track("miliastra://track/netease/42", "晴天 - 周杰伦");
        crate::interfaces::http::PlayTrackRequest {
            track_ref: track.track_ref,
            metadata: track.metadata,
            requester: String::new(),
        }
    };
    state
        .application
        .commands
        .play_track(request())
        .expect("first play track succeeds");

    let error = state
        .application
        .commands
        .play_track(request())
        .expect_err("duplicate play track is rejected");
    assert_eq!(error.status, 409);
    assert!(error.message.contains("队列已有"));

    let queue = state
        .application
        .queries
        .playback_queue_snapshot()
        .expect("playback queue snapshot");
    assert_eq!(queue.len(), 1);
}

#[test]
fn remote_next_builds_console_game_command() {
    let pending = ApplicationHttpCommandFacade::remote_control_command(
        "下一首".to_string(),
        "下一首",
        ModuleCommand::Playback(PlaybackCommand::Next),
    )
    .into_pending();

    assert_eq!(pending.routed.message_type, "控制台");
    assert_eq!(pending.routed.username, "控制台");
    assert_eq!(pending.routed.raw, "下一首");
    assert_eq!(pending.routed.user_command, "@下一首");
    assert!(matches!(
        pending.routed.command,
        ModuleCommand::Playback(PlaybackCommand::Next)
    ));
}

#[test]
fn remote_volume_builds_console_game_command() {
    let pending = ApplicationHttpCommandFacade::remote_control_command(
        "音量 60".to_string(),
        "音量",
        ModuleCommand::Playback(PlaybackCommand::Volume("60".to_string())),
    )
    .into_pending();

    assert_eq!(pending.routed.raw, "音量 60");
    assert_eq!(pending.routed.user_command, "@音量 60");
    assert!(matches!(
        pending.routed.command,
        ModuleCommand::Playback(PlaybackCommand::Volume(ref volume)) if volume == "60"
    ));
}

#[test]
fn remote_control_response_includes_trackable_task_id() {
    let state = test_state();
    let body = play_route(&[], &state).expect("play route");
    let response: Value = serde_json::from_str(&body).expect("play response json");
    let task_id = response["taskId"].as_u64().expect("task id");

    assert_eq!(response["queued"], true);
    assert_eq!(response["position"], 1);
    let tasks = state.recording.formal_tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, task_id);
    assert!(matches!(
        tasks[0].kind,
        RecordedFormalTaskKind::Command(ref pending)
            if matches!(
                pending.routed.command,
                ModuleCommand::Playback(PlaybackCommand::Resume)
            )
    ));
}

#[test]
fn waiting_formal_task_can_be_canceled() {
    let state = test_state();
    let body = pause_route(&[], &state).expect("pause route");
    let response: Value = serde_json::from_str(&body).expect("pause response json");
    let task_id = response["taskId"].as_u64().expect("task id");

    let cancel_body = task_cancel_route(&[("id".to_string(), task_id.to_string())], &state)
        .expect("cancel route");
    let canceled: Value = serde_json::from_str(&cancel_body).expect("cancel response json");

    assert_eq!(canceled["canceled"], true);
    assert_eq!(state.recording.cancellation_requests(), [task_id]);
    let tasks = state.recording.formal_tasks();
    assert_eq!(tasks.len(), 1);
    assert!(!tasks[0].queued);
}

#[test]
fn started_formal_task_accepts_a_cancellation_request() {
    let state = test_state();
    let body = pause_route(&[], &state).expect("pause route");
    let response: Value = serde_json::from_str(&body).expect("pause response json");
    let task_id = response["taskId"].as_u64().expect("task id");
    state.recording.mark_started(task_id);

    let body = task_cancel_route(&[("id".to_string(), task_id.to_string())], &state)
        .expect("running task cancellation request");
    let response: Value = serde_json::from_str(&body).expect("cancel response json");

    assert_eq!(response["canceled"], false);
    assert_eq!(response["cancellationRequested"], true);
    assert_eq!(state.recording.cancellation_requests(), [task_id]);
}

#[test]
fn task_cancel_contract_requires_authentication_and_post_before_submitting_id() {
    let mut state = test_state();
    let queued: Value = serde_json::from_str(&pause_route(&[], &state).expect("pause route"))
        .expect("pause response");
    let task_id = queued["taskId"].as_u64().expect("task id");
    let server = start_test_http_server(&mut state, "secret");
    let target = format!("/tasks/cancel?id={task_id}");

    let unauthenticated = http_post(server.local_addr(), &target, None);
    assert_eq!(unauthenticated.status_line, "HTTP/1.1 401 Unauthorized");
    assert!(state.recording.cancellation_requests().is_empty());

    let wrong_method = http_get(server.local_addr(), &target, Some("secret"));
    assert_eq!(wrong_method.status_line, "HTTP/1.1 405 Method Not Allowed");
    assert!(state.recording.cancellation_requests().is_empty());

    let canceled = http_post(server.local_addr(), &target, Some("secret"));
    assert_eq!(canceled.status_line, "HTTP/1.1 200 OK");
    assert_eq!(
        canceled.headers.get("content-type").map(String::as_str),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&canceled.body).expect("cancel response JSON")["ok"],
        true
    );
    assert_eq!(state.recording.cancellation_requests(), [task_id]);

    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn web_decision_submission_reaches_active_song_decision() {
    let state = test_state();
    let id = 42;

    let body = decision_submit_route(
        &[
            ("id".to_string(), id.to_string()),
            ("action".to_string(), "switch_source".to_string()),
        ],
        &state,
    )
    .expect("decision route");

    let response: Value = serde_json::from_str(&body).expect("decision response");
    assert_eq!(response["decisionId"], id);
    assert_eq!(response["submitted"], "switch_source");
    assert_eq!(
        state.recording.decisions(),
        [(id, DecisionAction::SwitchSource)]
    );
}

#[test]
fn console_chat_prefix_can_be_configured() {
    let state = test_state();

    let default_body = chat_send_route(&[("text".to_string(), "你好".to_string())], &state)
        .expect("default prefix");
    let default_value: Value = serde_json::from_str(&default_body).expect("json response");
    assert_eq!(default_value["message"], "[控制台]: 你好");

    let custom_body = chat_send_route(
        &[
            ("text".to_string(), "你好".to_string()),
            ("prefix".to_string(), "[远程] ".to_string()),
        ],
        &state,
    )
    .expect("custom prefix");
    let custom_value: Value = serde_json::from_str(&custom_body).expect("json response");
    assert_eq!(custom_value["message"], "[远程] 你好");

    let raw_body = chat_send_route(
        &[
            ("text".to_string(), "你好".to_string()),
            ("usePrefix".to_string(), "0".to_string()),
            ("prefix".to_string(), "[远程] ".to_string()),
        ],
        &state,
    )
    .expect("no prefix");
    let raw_value: Value = serde_json::from_str(&raw_body).expect("json response");
    assert_eq!(raw_value["message"], "你好");

    let tasks = state.recording.formal_tasks();
    let messages = tasks
        .iter()
        .map(|task| match &task.kind {
            RecordedFormalTaskKind::ConsoleChat { text, prefix } => {
                format!("{prefix}{text}")
            }
            other => panic!("unexpected task: {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(messages, ["[控制台]: 你好", "[远程] 你好", "你好"]);
}

#[test]
fn chat_send_requires_non_empty_text() {
    let error = normalize_required_text(Some("  "), "text").unwrap_err();

    assert_eq!(error.status, 400);
    assert!(error.message.contains("缺少text参数"));
}

#[test]
fn remote_song_command_preserves_literal_keyword() {
    let state = test_state();
    enqueue_remote_song(
        &[("keyword".to_string(), "测试曲  伴奏".to_string())],
        &state,
        false,
    )
    .expect("remote song command");
    let tasks = state.recording.formal_tasks();
    let RecordedFormalTaskKind::Command(pending) = &tasks[0].kind else {
        panic!("expected song command");
    };

    assert_eq!(pending.routed.message_type, "控制台");
    assert_eq!(pending.routed.username, "控制台");
    assert_eq!(pending.routed.raw, "点歌 测试曲  伴奏");
    match &pending.routed.command {
        ModuleCommand::SongRequest(song) => {
            assert_eq!(song.keyword, "测试曲  伴奏");
            assert_eq!(song.source, SongSource::QqMusic);
            assert!(!song.ai_assisted);
            assert!(song.friend_username.is_empty());
        }
        _ => panic!("expected song command"),
    }
}

#[test]
fn remote_song_command_builds_console_ai_song() {
    let state = test_state();
    state
        .application
        .commands
        .remote_song("伴奏".to_string(), "qqmusic".to_string(), true)
        .expect("remote ai song command");
    let tasks = state.recording.formal_tasks();
    let RecordedFormalTaskKind::Command(pending) = &tasks[0].kind else {
        panic!("expected song command");
    };

    assert_eq!(pending.routed.raw, "AI点歌 伴奏");
    match &pending.routed.command {
        ModuleCommand::SongRequest(song) => {
            assert_eq!(song.keyword, "伴奏");
            assert_eq!(song.source, SongSource::All);
            assert!(song.ai_assisted);
        }
        _ => panic!("expected song command"),
    }
}

#[test]
fn remote_song_command_supports_bilibili_source() {
    let state = test_state();
    state
        .application
        .commands
        .remote_song("测试曲".to_string(), "bilibili".to_string(), false)
        .expect("remote bilibili song command");
    let tasks = state.recording.formal_tasks();
    let RecordedFormalTaskKind::Command(pending) = &tasks[0].kind else {
        panic!("expected song command");
    };

    assert_eq!(pending.routed.raw, "B站点歌 测试曲");
    match &pending.routed.command {
        ModuleCommand::SongRequest(song) => {
            assert_eq!(song.source, SongSource::Bilibili);
            assert_eq!(song.prefix, "B站点歌");
        }
        _ => panic!("expected song command"),
    }
}

#[test]
fn queue_removal_by_id_survives_automatic_front_shift() {
    let state = test_state();
    for keyword in ["第一首", "第二首", "第三首"] {
        queue_add(
            &[
                ("keyword".to_string(), keyword.to_string()),
                ("source".to_string(), "qqmusic".to_string()),
            ],
            &state,
        )
        .expect("queue push");
    }
    let third_id = state
        .application
        .queries
        .playback_queue_snapshot()
        .expect("queue snapshot")[2]
        .id;
    let removed = queue_remove(&[], &state).expect("queue shift");
    let removed: Value = serde_json::from_str(&removed).expect("remove response");
    assert_eq!(removed["removed"]["keyword"], "第一首");

    let body =
        queue_remove(&[("id".to_string(), third_id.to_string())], &state).expect("remove by id");
    let response: Value = serde_json::from_str(&body).expect("remove response json");

    assert_eq!(response["removed"]["id"], third_id);
    assert_eq!(response["removed"]["keyword"], "第三首");
    let queue = state
        .application
        .queries
        .playback_queue_snapshot()
        .expect("queue snapshot");
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].keyword, "第二首");
}

#[test]
fn runtime_state_routes_preserve_patch_and_response_contracts() {
    let state = test_state();
    let saved = state_save(
            &[(
                "json".to_string(),
                r#"{"hallRemainingMinutes":42,"hallRemainingUpdatedAt":1234,"hallExpiringWarningSent":true}"#
                    .to_string(),
            )],
            &state,
        )
        .expect("state patch succeeds");
    let saved: Value = serde_json::from_str(&saved).expect("save response json");
    let snapshot: Value = serde_json::from_str(&state_json(&state).expect("state json"))
        .expect("state snapshot json");

    assert_eq!(saved, json!({ "ok": true }));
    assert_eq!(snapshot["hallRemainingMinutes"], 42);
    assert_eq!(snapshot["hallRemainingUpdatedAt"], 1234);
    assert_eq!(snapshot["hallExpiringWarningSent"], true);
    assert!(snapshot.get("hallRemainingMinutesNow").is_some());
    assert!(snapshot["playback"].get("previousRequests").is_none());

    state_save(
        &[(
            "json".to_string(),
            r#"{"hallRemainingMinutes":null,"hallRemainingUpdatedAt":null}"#.to_string(),
        )],
        &state,
    )
    .expect("state clear succeeds");
    let cleared: Value =
        serde_json::from_str(&state_json(&state).expect("state json")).expect("cleared state json");
    assert!(cleared["hallRemainingMinutes"].is_null());
    assert!(cleared["hallRemainingUpdatedAt"].is_null());
}

#[test]
fn remote_plain_song_rejects_multi_source() {
    let state = test_state();
    let error = state
        .application
        .commands
        .remote_song("测试曲".to_string(), "qqmusic,netease".to_string(), false)
        .unwrap_err();

    assert_eq!(error.status, 400);
    assert!(error.message.contains("source只允许"));
}

#[test]
fn screenshot_quality_is_bounded() {
    assert_eq!(parse_jpeg_quality(None).unwrap(), 88);
    assert_eq!(parse_jpeg_quality(Some("40")).unwrap(), 40);
    assert_eq!(parse_jpeg_quality(Some("100")).unwrap(), 100);
    assert!(parse_jpeg_quality(Some("39")).is_err());
    assert!(parse_jpeg_quality(Some("101")).is_err());
}

#[test]
fn chat_listener_mode_route_enqueues_secondary_switch() {
    let state = test_state();
    let query = vec![("mode".to_string(), "secondary".to_string())];

    let response = chat_listener_mode_route(&query, &state).expect("listener route");
    let response: Value = serde_json::from_str(&response).expect("listener response json");

    assert_eq!(response["queued"], true);
    assert_eq!(response["mode"], "primary");
    assert_eq!(response["pendingMode"], "secondary");
    assert_eq!(
        state.recording.mutations(),
        [RecordedMutation::ChatListenerModeRequest(
            ChatListenerMode::Secondary
        )]
    );
    let tasks = state.recording.formal_tasks();
    assert_eq!(tasks.len(), 1);
    assert!(matches!(
        tasks[0].kind,
        RecordedFormalTaskKind::ListenerMode(ChatListenerMode::Secondary)
    ));
}

#[test]
fn chat_listener_mode_enqueue_failure_rolls_back_request() {
    let state = test_state();
    state.recording.fail_listener_enqueue();
    let query = vec![("mode".to_string(), "secondary".to_string())];

    let error = chat_listener_mode_route(&query, &state).unwrap_err();

    assert_eq!(error.status, 500);
    assert_eq!(
        state.recording.mutations(),
        [
            RecordedMutation::ChatListenerModeRequest(ChatListenerMode::Secondary),
            RecordedMutation::ChatListenerModeCancel(ChatListenerMode::Secondary),
        ]
    );
    assert!(state.recording.formal_tasks().is_empty());
}

fn test_state() -> HttpTestState {
    test_state_with_player_port(HttpTestPlayerPort::successful())
}

/// 构造 bootstrap.http.access_token 为非空值的测试状态，用于验证配置中心
/// 路由对启动引导注入令牌的脱敏（http 段未入库，脱敏必须覆盖注入值）。
fn test_state_with_bootstrap_access_token(access_token: &str) -> HttpTestState {
    test_state_with_player_port_and_bootstrap_token(HttpTestPlayerPort::successful(), access_token)
}

#[test]
fn ai_models_route_requires_post_and_rejects_unknown_fields() {
    // POST 用面板当前值覆盖连接参数，因此登记为 body 路由；
    // 旧的只读 GET 保留给外部脚本，仍按只读放行。
    assert!(is_mutating_route("/ai/models"));
    assert!(body_route_spec("/ai/models").is_some());
    assert!(route_spec("/ai/models").is_some_and(|route| !route.mutating));

    let state = test_state();
    let unknown = br#"{"proxy":"http://127.0.0.1:1"}"#;
    let error = ai_models_body_route(unknown, &state).expect_err("unknown field");
    assert_eq!(error.status, 400, "{}", error.message);

    let not_json = b"not json";
    let error = ai_models_body_route(not_json, &state).expect_err("invalid JSON");
    assert_eq!(error.status, 400, "{}", error.message);
}

#[test]
fn ai_vision_status_route_registered_and_shape_degrades_without_guessing() {
    assert!(body_route_spec("/ai/vision/status").is_some());
    assert!(route_spec("/ai/vision/status").is_some_and(|route| !route.mutating));

    use crate::config::ai::{ModelCapabilities, ModelListError};
    use crate::features::ai_chat::VisionCaptureScope;

    let scope = VisionCaptureScope::PrimaryScreen;
    let supported = vision_status_payload(
        true,
        "vision-model",
        &scope,
        true,
        Ok(ModelCapabilities {
            supports_image: Some(true),
        }),
    );
    assert_eq!(supported["enabled"], true);
    assert_eq!(supported["model"], "vision-model");
    assert_eq!(supported["supports_image"], true);
    assert_eq!(supported["source"], "api");
    assert_eq!(supported["capture_scope"], "primary_screen");
    assert_eq!(supported["allow_full_screen"], true);

    let unknown = vision_status_payload(
        false,
        "plain-model",
        &scope,
        false,
        Ok(ModelCapabilities {
            supports_image: None,
        }),
    );
    assert_eq!(unknown["enabled"], false);
    assert_eq!(unknown["supports_image"], false);
    assert_eq!(unknown["source"], "unknown");

    let failed = vision_status_payload(
        true,
        "plain-model",
        &scope,
        true,
        Err(ModelListError::Request(
            "secret-key must not leak".to_string(),
        )),
    );
    assert_eq!(failed["supports_image"], false);
    assert_eq!(failed["source"], "unknown");
    assert!(!failed.to_string().contains("secret-key"));
    assert!(!failed.to_string().contains("base64"));

    let explicit_no = vision_status_payload(
        true,
        "text-only",
        &scope,
        true,
        Ok(ModelCapabilities {
            supports_image: Some(false),
        }),
    );
    assert_eq!(explicit_no["supports_image"], false);
    assert_eq!(explicit_no["source"], "api");
}

#[test]
fn ai_vision_status_overrides_merge_missing_and_empty() {
    let mut ai = crate::config::ai::AiConfig::default();
    let mut ai_chat = crate::features::ai_chat::AiChatConfig::default();
    ai_chat.vision.model = "saved-vision".to_string();
    ai_chat.model = "saved-chat".to_string();

    let sparse: AiVisionStatusOverrides = serde_json::from_str("{}").expect("empty");
    assert!(apply_ai_vision_status_overrides(&mut ai, &mut ai_chat, sparse).is_none());
    assert_eq!(ai_chat.vision.model, "saved-vision");

    let explicit: AiVisionStatusOverrides = serde_json::from_str(
        r#"{"model":"panel-model","provider":"custom","endpoint":"https://panel.example","api_key":"panel-key"}"#,
    )
    .expect("overrides");
    let model = apply_ai_vision_status_overrides(&mut ai, &mut ai_chat, explicit);
    assert_eq!(model.as_deref(), Some("panel-model"));
    assert_eq!(ai.provider, "custom");
    assert_eq!(ai.endpoint, "https://panel.example");
    assert_eq!(ai.api_key, "panel-key");
    assert_eq!(ai_chat.vision.model, "panel-model");
    assert_eq!(ai_chat.model, "panel-model");
}

#[test]
fn tts_models_route_registered_and_overrides_distinguish_missing_from_empty() {
    assert!(body_route_spec("/tts/models").is_some());
    assert!(route_spec("/tts/models").is_some_and(|route| !route.mutating));

    let sparse: TtsModelsOverrides = serde_json::from_str("{}").expect("missing fields");
    let sparse = tts_catalog_overrides(sparse);
    assert!(sparse.endpoint.is_none());
    assert!(sparse.api_key.is_none());

    let explicit_empty: TtsModelsOverrides =
        serde_json::from_str(r#"{"endpoint":"","api_key":""}"#).expect("empty fields");
    let explicit_empty = tts_catalog_overrides(explicit_empty);
    assert_eq!(explicit_empty.endpoint.as_deref(), Some(""));
    assert_eq!(explicit_empty.api_key.as_deref(), Some(""));

    // 换 endpoint 但没显式给 key：不能复用已保存 key 发到新地址。
    let endpoint_only: TtsModelsOverrides =
        serde_json::from_str(r#"{"endpoint":"https://other.example"}"#).expect("endpoint");
    let endpoint_only = tts_catalog_overrides(endpoint_only);
    assert_eq!(
        endpoint_only.endpoint.as_deref(),
        Some("https://other.example")
    );
    assert_eq!(endpoint_only.api_key.as_deref(), Some(""));

    let state = test_state();
    let unknown = br#"{"proxy":"http://127.0.0.1:1"}"#;
    let error = tts_models_body_route(unknown, &state).expect_err("unknown field");
    assert_eq!(error.status, 400, "{}", error.message);
    let not_json = b"not json";
    let error = tts_models_body_route(not_json, &state).expect_err("invalid JSON");
    assert_eq!(error.status, 400, "{}", error.message);
}

#[test]
fn tts_catalog_errors_map_to_actionable_statuses() {
    use super::ai_routes::tts_catalog_error;
    use crate::features::tts::TtsCatalogError;

    let auth = tts_catalog_error(TtsCatalogError::Auth("bad key".to_string()));
    assert_eq!(auth.status, 401);
    let rate = tts_catalog_error(TtsCatalogError::RateLimited("slow down".to_string()));
    assert_eq!(rate.status, 429);
    let timeout = tts_catalog_error(TtsCatalogError::Timeout("timeout".to_string()));
    assert_eq!(timeout.status, 504);
    let config = tts_catalog_error(TtsCatalogError::Config("bad".to_string()));
    assert_eq!(config.status, 400);
}

#[test]
fn ai_models_overrides_distinguish_missing_from_empty() {
    // 字段缺失 -> 沿用已保存配置；空串 -> 面板上确实是空的。
    // 二者混用会让用户清空 endpoint 时悄悄回落到旧网关。
    let mut config = crate::config::ai::AiConfig::default();
    config.endpoint = "https://saved.example/v1/chat/completions".to_string();
    config.responses_endpoint = "https://saved.example/v1/responses".to_string();

    let sparse: AiModelsOverrides =
        serde_json::from_str(r#"{"provider":"deepseek"}"#).expect("missing fields");
    apply_ai_model_overrides(&mut config, sparse);
    assert_eq!(config.provider, "deepseek");
    assert_eq!(config.endpoint, "https://saved.example/v1/chat/completions");
    assert_eq!(
        config.responses_endpoint,
        "https://saved.example/v1/responses"
    );

    let cleared: AiModelsOverrides =
        serde_json::from_str(r#"{"endpoint":"","responses_endpoint":""}"#).expect("empty values");
    apply_ai_model_overrides(&mut config, cleared);
    assert_eq!(config.endpoint, "");
    assert_eq!(config.responses_endpoint, "");
}

#[test]
fn model_list_config_errors_are_client_errors() {
    let error = model_list_error(ModelListError::Config("缺少 ai.endpoint".to_string()));
    assert_eq!(error.status, 400);
    assert!(error.message.contains("ai.endpoint"));

    // 上游/网络失败要给用户可读的 4xx（模型列表是用户主动触发，500「内部错误」
    // 只会让人以为服务坏了），但消息只带固定前缀与 provider 返回的简短原因。
    let error = model_list_error(ModelListError::Request("connect timeout".to_string()));
    assert_eq!(error.status, 400);
    assert!(
        error.message.contains("获取模型列表失败"),
        "{}",
        error.message
    );
}

#[test]
fn internal_errors_use_a_generic_message_instead_of_leaking_details() {
    let error = internal_error(anyhow!("读取配置失败: C:\\secret\\path\\config.yaml"));
    assert_eq!(error.status, 500);
    assert_eq!(error.message, "内部错误");
}

#[test]
fn access_token_matching_is_exact_and_length_safe() {
    let make = |token: &str| Request {
        method: "GET".to_string(),
        path: "/status".to_string(),
        query: Vec::new(),
        headers: {
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-miliastra-token",
                HeaderValue::from_str(token).expect("token header"),
            );
            headers
        },
        body: Vec::new(),
    };
    assert!(has_valid_access_token(&make("secret"), "secret"));
    assert!(!has_valid_access_token(&make("secret2"), "secret"));
    assert!(!has_valid_access_token(&make("sec"), "secret"));
    assert!(!has_valid_access_token(&make(""), "secret"));
    assert!(!has_valid_access_token(&make("SECRET"), "secret"));
}

#[test]
fn hall_state_patch_rejects_invalid_values_instead_of_silently_ignoring() {
    let mut patch = HashMap::new();
    patch.insert("hallRemainingMinutes".to_string(), serde_json::json!("abc"));
    assert_eq!(hall_state_patch(&patch).unwrap_err().status, 400);

    let mut patch = HashMap::new();
    patch.insert(
        "hallRemainingMinutes".to_string(),
        serde_json::json!(u64::MAX),
    );
    assert_eq!(hall_state_patch(&patch).unwrap_err().status, 400);

    let mut patch = HashMap::new();
    patch.insert(
        "hallRemainingUpdatedAt".to_string(),
        serde_json::json!("now"),
    );
    assert_eq!(hall_state_patch(&patch).unwrap_err().status, 400);

    let mut patch = HashMap::new();
    patch.insert(
        "hallExpiringWarningSent".to_string(),
        serde_json::json!("yes"),
    );
    assert_eq!(hall_state_patch(&patch).unwrap_err().status, 400);

    // 合法值与 null 清空保持可用。
    let mut patch = HashMap::new();
    patch.insert("hallRemainingMinutes".to_string(), serde_json::json!(null));
    patch.insert(
        "hallRemainingUpdatedAt".to_string(),
        serde_json::json!(123456),
    );
    patch.insert(
        "hallExpiringWarningSent".to_string(),
        serde_json::json!(true),
    );
    let result = hall_state_patch(&patch).expect("valid patch");
    assert_eq!(result.remaining_minutes, Some(None));
    assert_eq!(result.remaining_updated_at, Some(Some(123456)));
    assert_eq!(result.expiring_warning_sent, Some(true));
}

#[test]
fn search_source_route_requires_an_explicit_source() {
    let state = test_state();
    let error = search_source_route(&[], &state).unwrap_err();
    assert_eq!(error.status, 400);
    assert!(error.message.contains("source"));

    let query = [("source".to_string(), "qqmusic".to_string())];
    // 有 source 时不再报“必须提供 source”；缺 keyword 等其余参数属正常业务错误。
    let error = search_source_route(&query, &state).unwrap_err();
    assert!(!error.message.contains("必须提供 source"));
}

#[test]
fn startup_wonderland_partial_enqueue_reports_which_tasks_queued() {
    let state = test_state();
    state.recording.fail_startup_enqueue();
    let value: Value =
        serde_json::from_str(&enqueue_startup_wonderland(&state).expect("partial response"))
            .expect("response JSON");

    assert_eq!(value["ok"], true);
    assert_eq!(value["queued"], true);
    assert_eq!(value["allQueued"], false);
    assert_eq!(value["taskIds"].as_array().unwrap().len(), 1);
    assert_eq!(value["failed"][0]["index"], 1);
    assert!(
        value["failed"][0]["error"]
            .as_str()
            .unwrap()
            .contains("内部错误")
    );
}

#[test]
fn startup_wonderland_full_success_keeps_existing_contract() {
    let state = test_state();
    let value: Value =
        serde_json::from_str(&enqueue_startup_wonderland(&state).expect("full response"))
            .expect("response JSON");

    assert_eq!(value["ok"], true);
    assert_eq!(value["queued"], true);
    // 全部成功走原版响应契约（无 allQueued 字段）。
    assert!(value.get("allQueued").is_none());
    assert_eq!(value["taskIds"].as_array().unwrap().len(), 2);
    assert!(value.get("failed").is_none());
}

fn test_state_with_player_port(player: impl HttpPlayerPort + 'static) -> HttpTestState {
    test_state_with_player_port_and_bootstrap_token(player, "test-access-token")
}

fn test_state_with_player_port_and_bootstrap_token(
    player: impl HttpPlayerPort + 'static,
    access_token: &str,
) -> HttpTestState {
    test_state_with_shared_player_port(Arc::new(player), access_token)
}

/// 把播放器端口以 `Arc<dyn HttpPlayerPort>` 交给面板，返回测试状态。
///
/// 单独留一个入口是给"注入一个可继续观察的替身"用的：调用方自己保留
/// `Arc`，测试结束后再断言端口收到了哪些调用，不必去猜路由做了什么。
fn test_state_with_shared_player_port(
    player: Arc<dyn HttpPlayerPort>,
    access_token: &str,
) -> HttpTestState {
    let mut config: AppConfig =
        serde_norway::from_str(crate::config::bundled_config_yaml()).expect("default config");
    // 配置中心的 bootstrap 注入值：非空时用于验证 http.access_token 脱敏。
    config.http.access_token = access_token.to_string();
    let monitor = MonitorShared::new(20);
    let custom_workflow = custom_workflow_service_from_config_parts(
        &config.custom_workflows,
        &config.timing,
        &config.ocr,
    );
    let recording = Arc::new(RecordingHttpPort::new());
    let login = Arc::new(HttpTestLoginPort::default());
    // 配置中心：临时目录新建 ConfigStore，供 /config 系列路由读写。
    let config_root = std::env::temp_dir().join(format!("http-config-store-{}", Uuid::new_v4()));
    let database_path = config_root.join("deps/data/playback.sqlite3");
    fs::create_dir_all(database_path.parent().unwrap()).unwrap();
    let config_store: crate::config::SharedConfigStore = Arc::new(Mutex::new(
        crate::config::ConfigStore::open(
            &database_path,
            &config_root,
            crate::config::BootstrapConfig {
                database_path: database_path.clone(),
                http: config.http.clone(),
                logging: config.logging.clone(),
            },
        )
        .expect("open config store"),
    ));
    HttpTestState {
        state: HttpSharedState::new(
            HttpInterfaceConfig::new(
                config.http.clone(),
                config.screen.clone(),
                config.templates.clone(),
                config.moderation.clone(),
                config.startup.clone(),
                config.invite.clone(),
                config.timing.clone(),
                config.custom_workflows.clone(),
            ),
            monitor,
            Arc::new(Mutex::new(LatestFrameCache::default())),
            config_store,
            crate::config::LiveConfigs::from_config(&config),
            HttpApplicationPorts::new(
                Arc::new(ApplicationHttpCommandFacade::new(
                    recording.clone(),
                    custom_workflow,
                )),
                recording.clone(),
                recording.clone(),
                recording.clone(),
                player,
                login.clone(),
                Arc::new(HttpTestAiMusicPort),
                Arc::new(HttpTestAiMemoryPort),
            ),
        ),
        recording,
        config_root: Some(config_root),
    }
}

/// 从配置中心读取当前完整配置 JSON（load_full 序列化，含注入段，未脱敏），
/// 作为保存/校验请求的候选段基底（与 ConfigStore::save 的整段替换语义一致）。
fn full_config_sections(state: &HttpSharedState) -> Value {
    let store = state.config_store.lock().expect("config store");
    serde_json::to_value(store.load_full().expect("load full config")).expect("serialize config")
}

#[test]
fn config_routes_have_expected_methods() {
    for route in [
        "/config",
        "/config/schema",
        "/config/section",
        "/config/revisions",
    ] {
        assert!(!is_mutating_route(route), "{route} should allow GET");
        assert!(is_json_route(route), "{route} should return JSON");
    }
    for route in ["/config/validate", "/config/save", "/config/rollback"] {
        assert!(is_mutating_route(route), "{route} should require POST");
        assert!(is_json_route(route), "{route} should return JSON");
    }
}

#[test]
fn config_route_masks_secrets_and_reports_revision() {
    let state = test_state();
    // 保存含 api_key 的配置 → revision 2。
    let mut sections = full_config_sections(&state);
    sections["ai"]["api_key"] = json!("sk-test-http-123");
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let saved: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(saved["ok"], true);
    assert_eq!(saved["revision"], 2);

    let response: Value = serde_json::from_str(&config_route(&[], &state).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["revision"], 2);
    assert_eq!(
        response["schemaVersion"],
        crate::config::CONFIG_SCHEMA_VERSION
    );
    assert_eq!(response["sections"]["ai"]["api_key"], "••••••");
    // 数据库中的真实密钥必须保留（脱敏只影响展示）。
    let store = state.config_store.lock().unwrap();
    assert_eq!(store.load_full().unwrap().ai.api_key, "sk-test-http-123");
}

#[test]
fn config_route_keeps_relative_paths_unresolved() {
    // 显示值必须保持库中相对路径（deps/assets/...），不能返回解析后的绝对路径，
    // 否则 Web 表单回填绝对路径并在保存时把绝对路径写回配置库。
    let state = test_state();
    let response: Value = serde_json::from_str(&config_route(&[], &state).unwrap()).unwrap();
    let blue = response["sections"]["templates"]["blue_marker"]
        .as_str()
        .expect("blue_marker 必须是字符串");
    assert!(
        blue.starts_with("deps/assets/"),
        "显示值应保持相对路径，实际: {blue}"
    );
    let idioms = response["sections"]["idiom_chain"]["lexicon_path"]
        .as_str()
        .expect("lexicon_path 必须是字符串");
    assert!(
        idioms.starts_with("deps/assets/"),
        "成语词库显示值应保持相对路径，实际: {idioms}"
    );
    // http/logging 段不落库，必须由 bootstrap 注入且保持可显示。
    assert_eq!(response["sections"]["http"]["port"], 18888);
    assert!(response["sections"]["logging"]["dir"].is_string());
    // 与 load_full（运行态解析后）不同：显示值保持相对，运行值仍为绝对。
    let store = state.config_store.lock().unwrap();
    let runtime = store.load_full().unwrap();
    assert!(runtime.templates.blue_marker.is_absolute());
}

#[test]
fn config_schema_route_lists_all_sections_with_defaults() {
    let state = test_state();
    let response: Value = serde_json::from_str(&config_schema_route(&[], &state).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    let sections = response["sections"].as_array().expect("sections array");
    assert!(!sections.is_empty());
    let queue = sections
        .iter()
        .find(|section| section["name"] == "queue")
        .expect("queue section");
    let max_size = queue["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["path"] == "queue.max_size")
        .expect("queue.max_size field");
    assert_eq!(max_size["kind"]["type"], "int");
    assert_eq!(max_size["kind"]["min"], 1);
    assert_eq!(max_size["default"], 5);
    assert_eq!(max_size["effect"], "idleReload");
    assert_eq!(max_size["source"], "db");
    assert_eq!(max_size["nullable"], false);
    assert_eq!(max_size["managedBy"], Value::Null);
    // 视觉档案接管的字段必须在 schema 中标注，页面据此默认收起。
    let templates = sections
        .iter()
        .find(|section| section["name"] == "templates")
        .expect("templates section");
    let blue = templates["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["path"] == "templates.blue_marker")
        .expect("templates.blue_marker field");
    assert_eq!(blue["managedBy"], "visual");
    assert_eq!(
        templates["visualFields"].as_u64().unwrap() as usize,
        crate::config::visual::managed_paths()
            .iter()
            .filter(|path| path.starts_with("templates."))
            .count(),
        "templates.visualFields 必须与 managed_paths 的模板字段数一致"
    );
    let ocr = sections
        .iter()
        .find(|section| section["name"] == "ocr")
        .expect("ocr section");
    assert_eq!(
        ocr["visualFields"].as_u64().unwrap() as usize,
        crate::config::visual::managed_paths()
            .iter()
            .filter(|path| path.starts_with("ocr."))
            .count()
    );
    let http = sections
        .iter()
        .find(|section| section["name"] == "http")
        .expect("http section");
    let port = http["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["path"] == "http.port")
        .expect("http.port field");
    assert_eq!(port["effect"], "restart");
    assert_eq!(port["source"], "bootstrap");
    // secret 字段的类型。
    let ai = sections
        .iter()
        .find(|section| section["name"] == "ai")
        .expect("ai section");
    let api_key = ai["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["path"] == "ai.api_key")
        .expect("ai.api_key field");
    assert_eq!(api_key["kind"]["type"], "secret");
    // 统一后 ai 段只保留连接字段；提示词下放到各功能段。
    let wire_api = ai["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["path"] == "ai.wire_api")
        .expect("ai.wire_api field");
    assert_eq!(wire_api["kind"]["type"], "enum");
    assert!(
        ai["fields"]
            .as_array()
            .unwrap()
            .iter()
            .all(|field| field["path"] != "ai.system_prompt"),
        "ai 段不应再声明提示词字段"
    );
    let song_ai = sections
        .iter()
        .find(|section| section["name"] == "song_ai")
        .expect("song_ai section");
    let song_prompt = song_ai["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["path"] == "song_ai.system_prompt")
        .expect("song_ai.system_prompt field");
    assert_eq!(song_prompt["kind"]["type"], "text");
    // audio_cache 默认 null，但其子字段 default 用"启用后默认对象"提供
    // （Web「启用」开关预填来源，避免用户手填 JSON）。
    let playback = sections
        .iter()
        .find(|section| section["name"] == "playback")
        .expect("playback section");
    let cache_enabled = playback["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["path"] == "playback.audio_cache.enabled")
        .expect("audio_cache.enabled field");
    assert_eq!(cache_enabled["default"], json!(true));
    assert_eq!(cache_enabled["optionalParent"], true);
    assert_eq!(cache_enabled["effect"], "idleReload");
    let cache_dir = playback["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["path"] == "playback.audio_cache.directory")
        .expect("audio_cache.directory field");
    assert_eq!(cache_dir["default"], json!("deps/cache/audio"));
    let cache_max = playback["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["path"] == "playback.audio_cache.max_bytes_mb")
        .expect("audio_cache.max_bytes_mb field");
    assert_eq!(cache_max["default"], json!(20 * 1024));
}

#[test]
fn config_section_route_returns_values_and_revision() {
    let state = test_state();
    let response: Value = serde_json::from_str(
        &config_section_route(&[("name".to_string(), "queue".to_string())], &state).unwrap(),
    )
    .unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["name"], "queue");
    assert_eq!(response["label"], "点歌队列");
    assert_eq!(response["values"]["max_size"], 5);
    assert_eq!(response["revision"], 1);
    let fields = response["fields"].as_array().unwrap();
    assert!(fields.iter().any(|field| field["path"] == "queue.max_size"));
}

#[test]
fn config_section_route_unknown_section_fails() {
    let state = test_state();
    let error = config_section_route(&[("name".to_string(), "不存在".to_string())], &state)
        .expect_err("unknown section rejected");
    assert_eq!(error.status, 400);
    assert!(error.message.contains("配置段不存在"));
}

#[test]
fn config_section_route_masks_secret_fields() {
    let state = test_state();
    // 统一后只有 ai 段持有密钥：保存真实值 → revision 2。
    let mut sections = full_config_sections(&state);
    sections["ai"]["api_key"] = json!("sk-ai-real-1");
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let saved: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(saved["ok"], true);
    assert_eq!(saved["revision"], 2);

    // ai 段：api_key 必须掩码且响应不含真实值。
    let ai: Value = serde_json::from_str(
        &config_section_route(&[("name".to_string(), "ai".to_string())], &state).unwrap(),
    )
    .unwrap();
    assert_eq!(ai["values"]["api_key"], crate::config::SECRET_MASK);
    assert!(
        !serde_json::to_string(&ai["values"])
            .unwrap()
            .contains("sk-ai-real-1"),
        "ai 段不得泄漏真实 api_key"
    );

    // 统一后其它段不再持有密钥：既没有 api_key 字段，也不会出现任何明文。
    for section in ["song_ai", "song_review", "turtle_soup"] {
        let value: Value = serde_json::from_str(
            &config_section_route(&[("name".to_string(), section.to_string())], &state).unwrap(),
        )
        .unwrap();
        let serialized = serde_json::to_string(&value["values"]).unwrap();
        assert!(
            !serialized.contains("api_key"),
            "{section} 段不应再持有 api_key"
        );
        assert!(
            !serialized.contains("sk-ai-real-1"),
            "{section} 段不得泄漏 ai.api_key"
        );
    }

    // http 段：bootstrap 注入的 access_token 即使未保存也必须掩码。
    let http_token = state
        .config_store
        .lock()
        .unwrap()
        .bootstrap()
        .http
        .access_token
        .clone();
    let http: Value = serde_json::from_str(
        &config_section_route(&[("name".to_string(), "http".to_string())], &state).unwrap(),
    )
    .unwrap();
    assert_eq!(http["values"]["access_token"], crate::config::SECRET_MASK);
    if !http_token.is_empty() {
        assert!(
            !serde_json::to_string(&http["values"])
                .unwrap()
                .contains(&http_token),
            "http 段不得泄漏 bootstrap access_token"
        );
    }

    // 数据库中真实密钥必须保留（脱敏只影响展示）。
    let store = state.config_store.lock().unwrap();
    let full = store.load_full().unwrap();
    assert_eq!(full.ai.api_key, "sk-ai-real-1");
}

#[test]
fn config_routes_mask_non_empty_bootstrap_access_token() {
    // bootstrap http.access_token 非空时（未入库、由启动引导注入），
    // /config 与 /config/section?name=http 的响应都不得包含明文。
    let state = test_state_with_bootstrap_access_token("bootstrap-secret-token-123");

    let full: Value = serde_json::from_str(&config_route(&[], &state).unwrap()).unwrap();
    assert_eq!(
        full["sections"]["http"]["access_token"],
        crate::config::SECRET_MASK,
        "/config 中 http.access_token 必须掩码"
    );
    let serialized = serde_json::to_string(&full).unwrap();
    assert!(
        !serialized.contains("bootstrap-secret-token-123"),
        "/config 响应不得包含 bootstrap access_token 明文"
    );

    let section: Value = serde_json::from_str(
        &config_section_route(&[("name".to_string(), "http".to_string())], &state).unwrap(),
    )
    .unwrap();
    assert_eq!(
        section["values"]["access_token"],
        crate::config::SECRET_MASK,
        "/config/section 中 http.access_token 必须掩码"
    );
    assert!(
        !serde_json::to_string(&section["values"])
            .unwrap()
            .contains("bootstrap-secret-token-123"),
        "/config/section 响应不得包含 bootstrap access_token 明文"
    );

    // 脱敏只影响展示：bootstrap 中的真实令牌必须原样保留。
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .bootstrap()
            .http
            .access_token,
        "bootstrap-secret-token-123",
        "bootstrap 中的真实 access_token 必须保留"
    );
}

#[test]
fn config_revisions_route_lists_history() {
    let state = test_state();
    let response: Value =
        serde_json::from_str(&config_revisions_route(&[], &state).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    let revisions = response["revisions"].as_array().unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0]["revision"], 1);
    assert!(revisions[0]["createdAtMs"].as_u64().is_some());
}

#[test]
fn config_validate_route_reports_field_errors() {
    let state = test_state();
    let mut sections = full_config_sections(&state);
    sections["window"]["content_width"] = json!(0);
    let body = serde_json::to_string(&json!({ "sections": sections })).unwrap();
    let response: Value =
        serde_json::from_str(&config_validate_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    let errors = response["errors"].as_array().expect("errors array");
    assert!(!errors.is_empty());
    assert!(
        errors
            .iter()
            .any(|error| error["field"] == "window.content_width")
    );
    assert!(errors.iter().any(|error| error["section"] == "window"));
}

#[test]
fn config_validate_route_rejects_missing_sections() {
    let state = test_state();
    let error = config_validate_route(b"{}", &state).expect_err("missing sections rejected");
    assert_eq!(error.status, 400);
    assert!(error.message.contains("sections"));
    // 段值不是对象。
    let error = config_validate_route(r#"{"sections":{"queue":[1,2]}}"#.as_bytes(), &state)
        .expect_err("non-object section rejected");
    assert_eq!(error.status, 400);
    // 非 JSON 请求体。
    let error = config_validate_route(b"not-json", &state).expect_err("invalid JSON rejected");
    assert_eq!(error.status, 400);
}

#[test]
fn config_save_route_persists_and_reports_changed_fields() {
    let state = test_state();
    let mut sections = full_config_sections(&state);
    sections["queue"]["max_size"] = json!(20);
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let response: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["revision"], 2);
    let changed = response["changedFields"].as_array().unwrap();
    assert!(changed.contains(&json!("queue.max_size")));
    assert_eq!(response["restartRequired"], false);
    assert!(response["restartFields"].as_array().unwrap().is_empty());
    assert_eq!(response["reloadScheduled"], true);
    assert!(
        response["reloadFields"]
            .as_array()
            .unwrap()
            .contains(&json!("queue.max_size"))
    );
    assert!(
        response["runtimeReloadFields"]
            .as_array()
            .unwrap()
            .contains(&json!("queue.max_size"))
    );
    assert!(
        !response["appliedLiveFields"]
            .as_array()
            .unwrap()
            .contains(&json!("queue.max_size"))
    );
    assert!(state.live_configs.has_pending_reload());
    assert!(
        state
            .live_configs
            .pending_reload_fields()
            .contains("queue.max_size")
    );
    let store = state.config_store.lock().unwrap();
    assert_eq!(store.load_full().unwrap().queue.max_size, 20);
}

#[test]
fn playback_configuration_uses_the_stricter_reload_barrier() {
    let state = test_state();
    let sections = full_config_sections(&state);
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let warm_up: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(warm_up["revision"], 2);

    let mut sections = full_config_sections(&state);
    let current = sections["playback"]["credential_directory"]
        .as_str()
        .unwrap();
    sections["playback"]["credential_directory"] = json!(format!("{current}-alternate"));
    let body = serde_json::to_string(&json!({ "baseRevision": 2, "sections": sections })).unwrap();
    let response: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();

    assert!(
        response["playbackReloadFields"]
            .as_array()
            .unwrap()
            .contains(&json!("playback.credential_directory"))
    );
    assert!(
        response["runtimeReloadFields"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(state.live_configs.pending_reload_requires_playback_idle());
}

#[test]
fn playback_runtime_settings_apply_live_immediately() {
    let state = test_state();
    let sections = full_config_sections(&state);
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let warm_up: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(warm_up["revision"], 2);

    let mut sections = full_config_sections(&state);
    let current = sections["playback"]["login_timeout_ms"].as_u64().unwrap();
    sections["playback"]["login_timeout_ms"] = json!(current + 1);
    let body = serde_json::to_string(&json!({ "baseRevision": 2, "sections": sections })).unwrap();
    let response: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();

    // playback.login_timeout_ms 已是 Live：保存后立即生效，不再排进重载队列。
    assert!(
        response["appliedLiveFields"]
            .as_array()
            .unwrap()
            .contains(&json!("playback.login_timeout_ms"))
    );
    assert!(
        response["runtimeReloadFields"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        response["playbackReloadFields"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn config_save_route_applies_live_fields_to_shared_values() {
    let state = test_state();
    // 预热：load_full 返回的是绝对路径，先按原值提交一次，使库中值与候选
    // 基底一致（避免路径解析差异污染后续变更集合），revision 2。
    let sections = full_config_sections(&state);
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let warm_up: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(warm_up["ok"], true);
    assert_eq!(warm_up["revision"], 2);

    // 仅变更 Live 字段：队列保护与主循环间隔 → 无需重启。
    let mut sections = full_config_sections(&state);
    sections["queue"]["protect_current_song_until_finished"] = json!(false);
    sections["timing"]["loop_idle_ms"] = json!(123);
    sections["custom_workflows"]["templates"]["hot-test"] = json!("deps/templates/hot-test.png");
    let body = serde_json::to_string(&json!({ "baseRevision": 2, "sections": sections })).unwrap();
    let response: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["revision"], 3);
    assert!(
        response["appliedLiveFields"]
            .as_array()
            .unwrap()
            .contains(&json!("queue.protect_current_song_until_finished")),
        "live 字段必须进入 appliedLiveFields: {}",
        response
    );
    assert!(
        response["appliedLiveFields"]
            .as_array()
            .unwrap()
            .contains(&json!("timing.loop_idle_ms"))
    );
    assert!(
        response["appliedLiveFields"]
            .as_array()
            .unwrap()
            .contains(&json!("custom_workflows.templates.hot-test"))
    );
    assert_eq!(
        response["restartRequired"], false,
        "仅 live 变更时不得要求重启: {}",
        response
    );
    assert!(response["restartFields"].as_array().unwrap().is_empty());
    assert_eq!(response["reloadScheduled"], false);
    assert!(response["reloadFields"].as_array().unwrap().is_empty());
    assert!(
        response["runtimeReloadFields"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        response["playbackReloadFields"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // 共享热更新值必须已覆盖：运行态读取点立即看到新值（不虚报已生效）。
    assert!(
        !*state
            .live_configs
            .queue_protect_current_song
            .read()
            .unwrap()
    );
    assert_eq!(state.live_configs.snapshot().timing.loop_idle_ms, 123);
    assert!(
        state
            .live_configs
            .snapshot()
            .custom_workflows
            .templates
            .contains_key("hot-test")
    );
    assert!(
        !state
            .config_store
            .lock()
            .unwrap()
            .load_full()
            .unwrap()
            .queue
            .protect_current_song_until_finished,
        "库中值必须同步落盘"
    );

    // 混合变更（Live + IdleReload）：即时字段立即应用，重建字段登记闲置重载。
    let mut sections = full_config_sections(&state);
    sections["queue"]["protect_current_song_until_finished"] = json!(true);
    sections["queue"]["max_size"] = json!(30);
    sections["window"]["focus_point"]["x"] = json!(321);
    let body = serde_json::to_string(&json!({ "baseRevision": 3, "sections": sections })).unwrap();
    let response: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["restartRequired"], false);
    assert!(response["restartFields"].as_array().unwrap().is_empty());
    assert_eq!(response["reloadScheduled"], true);
    assert!(
        response["appliedLiveFields"]
            .as_array()
            .unwrap()
            .contains(&json!("queue.protect_current_song_until_finished"))
    );
    assert!(
        response["reloadFields"]
            .as_array()
            .unwrap()
            .contains(&json!("queue.max_size"))
    );
    assert!(
        response["reloadFields"]
            .as_array()
            .unwrap()
            .contains(&json!("window.focus_point.x")),
        "Point 子路径必须继承父字段的 idleReload 效果: {}",
        response
    );
    assert_eq!(
        response["runtimeReloadFields"], response["reloadFields"],
        "本轮只有普通运行态重载字段"
    );
    assert!(
        *state
            .live_configs
            .queue_protect_current_song
            .read()
            .unwrap()
    );
    assert_eq!(
        state.live_configs.snapshot().queue.max_size,
        crate::config::AppConfig::default().queue.max_size,
        "已落库的 idleReload 字段不得提前进入有效运行态快照"
    );
}

#[test]
fn config_rollback_route_applies_live_fields_to_shared_values() {
    let state = test_state();
    // 预热：先按原值提交一次使库中值与候选基底一致，revision 2。
    let sections = full_config_sections(&state);
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let warm_up: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(warm_up["revision"], 2);
    // 保存 live 字段（protect=false）→ revision 3，共享值立即变化。
    let mut sections = full_config_sections(&state);
    sections["queue"]["protect_current_song_until_finished"] = json!(false);
    let body = serde_json::to_string(&json!({ "baseRevision": 2, "sections": sections })).unwrap();
    config_save_route(body.as_bytes(), &state).unwrap();
    assert!(
        !*state
            .live_configs
            .queue_protect_current_song
            .read()
            .unwrap()
    );
    // 回滚到 revision 2（默认 protect=true）→ 共享值恢复为 true。
    let body = serde_json::to_string(&json!({ "revision": 2, "baseRevision": 3 })).unwrap();
    let response: Value =
        serde_json::from_str(&config_rollback_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    assert!(
        response["appliedLiveFields"]
            .as_array()
            .unwrap()
            .contains(&json!("queue.protect_current_song_until_finished"))
    );
    assert!(
        *state
            .live_configs
            .queue_protect_current_song
            .read()
            .unwrap()
    );
}

#[test]
fn config_save_succeeds_even_when_live_apply_fails() {
    let state = test_state();
    // 落库成功：手动走 store.save（等价于 config_save_route 的保存成功分支）。
    let mut sections = full_config_sections(&state);
    let current = sections["timing"]["loop_idle_ms"].as_u64().unwrap();
    sections["timing"]["loop_idle_ms"] = json!(current + 1);
    let mut store = state.config_store.lock().unwrap();
    let outcome = store
        .save(1, sections.as_object().expect("sections 对象").clone())
        .unwrap();
    assert_eq!(outcome.revision, 2);

    // 模拟「落库成功后热更新应用阶段读取失败」：从另一连接破坏 config_sections 表
    // （真实场景：保存提交后存储异常/被外部工具修改，apply 阶段 load_full 失败）。
    let database_path = state
        .config_root
        .as_ref()
        .expect("config root")
        .join("deps/data/playback.sqlite3");
    let connection = rusqlite::Connection::open(&database_path).expect("open sqlite");
    connection
        .execute_batch("DROP TABLE config_sections")
        .expect("drop config_sections");
    drop(connection);
    // 模拟必须使 apply 阶段读取失败，否则测试失去意义。
    assert!(store.load_full().is_err(), "破坏表后 load_full 必须失败");

    // 保存成功分支的收尾：apply 失败不把已提交事务误报为失败，但 Live 字段
    // 必须降级为闲置重载，不能继续宣称已经立即生效。
    let response: Value = serde_json::from_str(
        &save_outcome_response_after_apply(&state, &store, outcome, "配置已保存")
            .expect("save response"),
    )
    .expect("response JSON");
    assert_eq!(response["ok"], true);
    assert_eq!(response["revision"], 2);
    assert!(response["appliedLiveFields"].as_array().unwrap().is_empty());
    assert!(
        response["runtimeReloadFields"]
            .as_array()
            .unwrap()
            .contains(&json!("timing.loop_idle_ms"))
    );
    assert_eq!(response["reloadScheduled"], true);
    assert!(state.live_configs.has_pending_reload());
}

#[test]
fn config_save_route_stale_base_revision_conflicts() {
    let state = test_state();
    let sections = full_config_sections(&state);
    let body = serde_json::to_string(&json!({ "baseRevision": 0, "sections": sections })).unwrap();
    let response: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], false);
    assert_eq!(response["code"], "config_conflict");
    assert_eq!(response["message"], "配置已被其他修改，请刷新后重试");
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .current_revision()
            .unwrap(),
        1,
        "冲突时不得写库"
    );
}

#[test]
fn config_save_route_requires_base_revision() {
    let state = test_state();
    let sections = full_config_sections(&state);
    let body = serde_json::to_string(&json!({ "sections": sections })).unwrap();
    let error = config_save_route(body.as_bytes(), &state).expect_err("missing baseRevision");
    assert_eq!(error.status, 400);
    assert!(error.message.contains("baseRevision"));
}

#[test]
fn config_save_route_reports_validation_failure_without_writing() {
    let state = test_state();
    let mut sections = full_config_sections(&state);
    sections["window"]["content_width"] = json!(0);
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let response: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], false);
    assert_eq!(response["code"], "config_validation_failed");
    assert_eq!(response["message"], "配置校验失败");
    assert!(
        response["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|error| error["field"] == "window.content_width")
    );
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .current_revision()
            .unwrap(),
        1,
        "校验失败时不得写库"
    );
}

#[test]
fn config_save_route_secret_mask_submission_keeps_previous_value() {
    let state = test_state();
    // 先保存真实密钥 → revision 2。
    let mut sections = full_config_sections(&state);
    sections["ai"]["api_key"] = json!("sk-http-secret");
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let saved: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(saved["ok"], true);
    assert_eq!(saved["revision"], 2);

    // Web 表单回传掩码重新提交 → 密钥保留 → revision 3，changedFields 不含密钥。
    let mut sections = full_config_sections(&state);
    sections["ai"]["api_key"] = json!(crate::config::SECRET_MASK);
    let body = serde_json::to_string(&json!({ "baseRevision": 2, "sections": sections })).unwrap();
    let response: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["revision"], 3);
    assert!(
        !response["changedFields"]
            .as_array()
            .unwrap()
            .contains(&json!("ai.api_key"))
    );
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .load_full()
            .unwrap()
            .ai
            .api_key,
        "sk-http-secret",
        "掩码提交不得覆盖已保存的密钥"
    );
}

#[test]
fn config_rollback_route_restores_previous_revision() {
    let state = test_state();
    // queue.max_size = 20 → revision 2。
    let mut sections = full_config_sections(&state);
    sections["queue"]["max_size"] = json!(20);
    let body = serde_json::to_string(&json!({ "baseRevision": 1, "sections": sections })).unwrap();
    let saved: Value =
        serde_json::from_str(&config_save_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(saved["revision"], 2);
    // queue.max_size = 30 → revision 3。
    let mut sections = full_config_sections(&state);
    sections["queue"]["max_size"] = json!(30);
    let body = serde_json::to_string(&json!({ "baseRevision": 2, "sections": sections })).unwrap();
    config_save_route(body.as_bytes(), &state).unwrap();

    // 回滚到 revision 2 → 新版本 4，queue.max_size 恢复 20。
    let body = serde_json::to_string(&json!({ "revision": 2, "baseRevision": 3 })).unwrap();
    let response: Value =
        serde_json::from_str(&config_rollback_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["revision"], 4);
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .load_full()
            .unwrap()
            .queue
            .max_size,
        20,
        "回滚后必须恢复目标版本的值"
    );

    // 不存在的目标版本 → config_revision_not_found。
    let body = serde_json::to_string(&json!({ "revision": 99, "baseRevision": 4 })).unwrap();
    let response: Value =
        serde_json::from_str(&config_rollback_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], false);
    assert_eq!(response["code"], "config_revision_not_found");

    // 旧页面基于过期 revision 发起回滚时必须冲突，不能覆盖新配置。
    let body = serde_json::to_string(&json!({ "revision": 2, "baseRevision": 3 })).unwrap();
    let response: Value =
        serde_json::from_str(&config_rollback_route(body.as_bytes(), &state).unwrap()).unwrap();
    assert_eq!(response["ok"], false);
    assert_eq!(response["code"], "config_conflict");
}

#[test]
fn config_endpoints_require_access_token() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "secret");
    let address = server.local_addr();

    for target in [
        "/config",
        "/config/schema",
        "/config/section?name=queue",
        "/config/revisions",
        "/config/validate",
        "/config/save",
        "/config/rollback",
        "/player/login/status",
    ] {
        let response = http_get(address, target, None);
        assert_eq!(
            response.status_line, "HTTP/1.1 401 Unauthorized",
            "{target}"
        );
    }
    // 携带正确 token 后可正常访问。
    let response = http_get(address, "/config", Some("secret"));
    assert_eq!(response.status_line, "HTTP/1.1 200 OK");
    let value: Value = serde_json::from_str(&response.body).expect("config JSON");
    assert_eq!(value["ok"], true);
    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn visual_profile_preview_is_read_only_and_import_preserves_other_settings() {
    let state = test_state();
    let exported: Value = serde_json::from_str(&config_visual_route(&[], &state).unwrap()).unwrap();
    let mut profile = exported["profile"].clone();
    assert!(
        profile["templates"]["blue_marker"]
            .as_str()
            .unwrap()
            .ends_with("chat-marker-blue.png")
    );
    assert!(profile.get("custom_workflows").is_none());
    profile["thresholds"]["builtin"] = json!(0.81);
    profile["chat_geometry"]["marker_search_width"] = json!(72);
    profile["matching"]["panel_downsample_factors"] = json!({"confirm_button":2});
    let before = state.config_store.lock().unwrap().current_value().unwrap();
    let preview_body = serde_json::to_vec(&json!({"profile":profile})).unwrap();
    let preview: Value =
        serde_json::from_str(&config_visual_preview_route(&preview_body, &state).unwrap()).unwrap();
    assert_eq!(preview["ok"], true);
    assert_eq!(preview["differences"].as_array().unwrap().len(), 3);
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .current_revision()
            .unwrap(),
        1
    );
    let body =
        serde_json::to_vec(&json!({"baseRevision":preview["revision"],"profile":profile})).unwrap();
    let result: Value =
        serde_json::from_str(&config_visual_import_route(&body, &state).unwrap()).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["reloadScheduled"], true);
    let saved = state.config_store.lock().unwrap().current_value().unwrap();
    assert_eq!(saved["templates"]["marker_threshold"], 0.81);
    assert_eq!(saved["ocr"]["marker_search_width"], 72);
    assert_eq!(
        saved["templates"]["panel_downsample_factors"]["confirm_button"],
        2
    );
    for key in ["custom_workflows", "ai", "timing", "playback"] {
        assert_eq!(saved[key], before[key]);
    }
    let stale: Value =
        serde_json::from_str(&config_visual_import_route(&body, &state).unwrap()).unwrap();
    assert_eq!(stale["code"], "config_conflict");
}

#[test]
fn visual_profile_rejects_incomplete_or_invalid_geometry_without_writing() {
    let state = test_state();
    let exported: Value = serde_json::from_str(&config_visual_route(&[], &state).unwrap()).unwrap();
    let mut profile = exported["profile"].clone();
    profile["regions"]["chat"]["width"] = json!(u64::MAX);
    let body = serde_json::to_vec(&json!({"profile":profile,"baseRevision":1})).unwrap();
    assert!(config_visual_import_route(&body, &state).is_err());
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .current_revision()
            .unwrap(),
        1
    );
    let mut bad = exported["profile"].clone();
    bad["matching"]["panel_downsample_factors"] = json!({"unknown":2});
    let body = serde_json::to_vec(&json!({"profile":bad})).unwrap();
    let rejected: Value =
        serde_json::from_str(&config_visual_preview_route(&body, &state).unwrap()).unwrap();
    assert_eq!(rejected["ok"], false);
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .current_revision()
            .unwrap(),
        1
    );
    assert!(is_mutating_route("/config/visual/import"));
    assert!(!is_mutating_route("/config/visual"));
}

#[test]
fn commands_catalog_route_serves_the_panel_contract_over_real_http() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");

    let response = http_get(server.local_addr(), "/commands/catalog", None);

    assert_eq!(response.status_line, "HTTP/1.1 200 OK");
    let value: Value = serde_json::from_str(&response.body).expect("catalog JSON");
    // 面板契约：顶层两个字段，groups 非空。
    assert!(value["commandsEnabled"].is_boolean());
    let groups = value["groups"].as_array().expect("groups 数组");
    assert!(!groups.is_empty(), "命令目录不应为空");
    // 首组必须是点歌（面板按此顺序渲染）。
    assert_eq!(groups[0]["name"], "点歌");
    // 抽查一条命令的字段齐全，且别名已归并。
    let all_commands: Vec<&Value> = groups
        .iter()
        .flat_map(|group| group["commands"].as_array().expect("commands 数组"))
        .collect();
    let song = all_commands
        .iter()
        .find(|command| command["id"] == "@QQ点歌")
        .expect("QQ点歌 已登记");
    let aliases = song["aliases"].as_array().expect("aliases 数组");
    assert!(
        aliases.iter().any(|alias| alias == "点歌"),
        "默认点歌别名应归并到QQ点歌条目下"
    );
    assert_eq!(song["prefix"], "@");
    // 面板逐字段读取这些键；后端少给一个就会渲染成空白。
    assert!(song["openEnded"].is_boolean());
    assert!(song["enabled"].is_boolean());
    assert!(song["usage"].is_array());
    assert!(song["examples"].is_array());
    assert!(song["summary"].is_string());
    assert!(song["authorities"].is_array());

    // 会话态玩法必须如实标注 openEnded=true，而不是伪装成普通命令。
    let open_ended: Vec<&str> = all_commands
        .iter()
        .filter(|command| command["openEnded"] == true)
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert!(
        open_ended.contains(&"成语接龙") && open_ended.contains(&"斗地主"),
        "会话中可自由输入的玩法要标注 openEnded，实际：{open_ended:?}"
    );
    assert!(
        !open_ended.contains(&"海龟汤"),
        "海龟汤只认固定关键词，不应标注为可自由输入"
    );

    server.shutdown().expect("shutdown HTTP server");
}

#[test]
fn command_policy_panel_save_is_live_and_revision_safe() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let catalog: Value =
        serde_json::from_str(&http_get(server.local_addr(), "/commands/catalog", None).body)
            .unwrap();
    let revision = catalog["revision"].as_u64().unwrap();
    let body = json!({"baseRevision":revision,"items":[{"id":"@QQ点歌","enabled":false,"minimumRole":"admin"}]}).to_string();
    let response = http_post_json(server.local_addr(), "/commands/policy", &body, None);
    assert_eq!(response.status_line, "HTTP/1.1 200 OK");
    let saved: Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(saved["ok"], true, "{}", response.body);
    let policy = &state.live_configs.snapshot().command_access.overrides["@QQ点歌"];
    assert!(!policy.enabled);
    assert_eq!(serde_json::to_value(policy.minimum_role).unwrap(), "admin");
    let stale = http_post_json(server.local_addr(), "/commands/policy", &body, None);
    let stale: Value = serde_json::from_str(&stale.body).unwrap();
    assert_eq!(stale["code"], "config_conflict");
    let revision = state
        .config_store
        .lock()
        .unwrap()
        .current_revision()
        .unwrap();
    let invalid = json!({"baseRevision":revision,"items":[{"id":"@不存在的命令","enabled":true,"minimumRole":"user"}]}).to_string();
    let response = http_post_json(server.local_addr(), "/commands/policy", &invalid, None);
    assert_ne!(response.status_line, "HTTP/1.1 200 OK");
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .current_revision()
            .unwrap(),
        revision
    );
    server.shutdown().unwrap();
}

#[test]
fn song_platform_panel_catalog_and_policy_save_are_independent_and_live() {
    use crate::features::command_access::{CommandPermission, catalog_policy};
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();
    let catalog: Value =
        serde_json::from_str(&http_get(address, "/commands/catalog", None).body).unwrap();
    let rows: Vec<&Value> = catalog["groups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|group| group["commands"].as_array().unwrap())
        .collect();
    // 默认平台下拉只提供 QQ / 网易 / 酷狗。B站 是独立命令（默认好友门槛），
    // 一旦允许它当 @点歌 的默认平台，apply_default_song_source 就会在权限判定**之前**
    // 把 @点歌 改写成 @B站点歌，而面板上没有 @点歌 这一行可改，用户看不出被拒原因。
    let platforms: Vec<&str> = catalog["songPlatforms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["value"].as_str().unwrap())
        .collect();
    assert_eq!(platforms, ["qqmusic", "netease", "kugou"]);
    assert!(!platforms.contains(&"bilibili"));
    assert_eq!(catalog["defaultSongSource"], "qqmusic");
    assert_eq!(catalog["defaultSongSourceSelectable"], true);
    for id in ["@QQ点歌", "@网易点歌", "@酷狗点歌", "@AI点歌"] {
        let matches: Vec<_> = rows.iter().filter(|row| row["id"] == id).collect();
        assert_eq!(
            matches.len(),
            1,
            "platform must have one independent row: {id}"
        );
        assert_eq!(matches[0]["minimumRole"], "user", "{id}");
        assert_eq!(matches[0]["enabled"], true, "{id}");
    }
    // `@B站点歌` 在命令目录里声明 authorities: &[Friend]，面板必须如实反映。
    let bilibili: Vec<_> = rows.iter().filter(|row| row["id"] == "@B站点歌").collect();
    assert_eq!(bilibili.len(), 1);
    assert_eq!(bilibili[0]["minimumRole"], "friend");
    assert_eq!(bilibili[0]["enabled"], true);
    assert!(!rows.iter().any(|row| row["id"] == "@点歌"));
    assert!(!rows.iter().any(|row| {
        row["name"]
            .as_str()
            .is_some_and(|name| name.contains("搜索"))
    }));
    let revision = catalog["revision"].as_u64().unwrap();
    let body = json!({"baseRevision":revision,"defaultSongSource":"netease","items":[
        {"id":"@QQ点歌","enabled":false,"minimumRole":"friend"},
        {"id":"@网易点歌","enabled":true,"minimumRole":"admin"},
        {"id":"@酷狗点歌","enabled":true,"minimumRole":"user"},
        {"id":"@B站点歌","enabled":true,"minimumRole":"owner"},
        {"id":"@AI点歌","enabled":false,"minimumRole":"admin"}
    ]})
    .to_string();
    let response = http_post_json(address, "/commands/policy", &body, None);
    assert_eq!(response.status_line, "HTTP/1.1 200 OK", "{}", response.body);
    let saved: Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(saved["ok"], true, "{}", response.body);
    let snapshot = state.live_configs.snapshot();
    assert_eq!(
        snapshot.command_access.default_song_source.as_deref(),
        Some("netease")
    );
    for (id, enabled, role) in [
        ("@QQ点歌", false, CommandPermission::Friend),
        ("@网易点歌", true, CommandPermission::Admin),
        ("@酷狗点歌", true, CommandPermission::User),
        ("@B站点歌", true, CommandPermission::Owner),
        ("@AI点歌", false, CommandPermission::Admin),
    ] {
        let policy = catalog_policy(&snapshot.command_access, id).unwrap();
        assert_eq!(policy.enabled, enabled, "{id}");
        assert_eq!(policy.minimum_role, role, "{id}");
    }
    let updated: Value =
        serde_json::from_str(&http_get(address, "/commands/catalog", None).body).unwrap();
    assert_eq!(updated["defaultSongSource"], "netease");
    assert!(updated["revision"].as_u64().unwrap() > revision);
    for (id, enabled, role) in [
        ("@QQ点歌", false, "friend"),
        ("@网易点歌", true, "admin"),
        ("@酷狗点歌", true, "user"),
        ("@B站点歌", true, "owner"),
        ("@AI点歌", false, "admin"),
    ] {
        let row = updated["groups"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|group| group["commands"].as_array().unwrap())
            .find(|row| row["id"] == id)
            .unwrap();
        assert_eq!(row["enabled"], enabled, "{id}");
        assert_eq!(row["minimumRole"], role, "{id}");
    }
    server.shutdown().unwrap();
}

/// 历史配置把默认平台存成 B站 时，面板必须**如实**显示它不可选。
///
/// 过滤掉 bilibili 只改了「默认平台下拉」，没有改 validate（B站 仍是合法的
/// SongSource，运行期 `apply_default_song_source` 照旧按它改写 `@点歌`）。
/// 因此这里的关键不是「自动修好老配置」，而是**不许静默显示成 QQ**：
/// 下拉若按选项列表渲染，未命中会默认选中第一项，用户以为存的是 QQ，
/// 实际仍按 B站（好友门槛）判定。
#[test]
fn legacy_bilibili_default_song_source_is_reported_unselectable_in_catalog() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();
    {
        let mut sections = full_config_sections(&state);
        sections["command_access"]["default_song_source"] = json!("bilibili");
        let mut store = state.config_store.lock().unwrap();
        let base = store.current_revision().unwrap();
        store
            .save(base, sections.as_object().expect("sections 对象").clone())
            .expect("legacy bilibili default source still saves");
    }
    let catalog: Value =
        serde_json::from_str(&http_get(address, "/commands/catalog", None).body).unwrap();
    // 值原样回传：面板据此展示「B站（不能作为默认平台）」，不谎报成 QQ。
    assert_eq!(catalog["defaultSongSource"], "bilibili");
    assert_eq!(catalog["defaultSongSourceSelectable"], false);
    let platforms: Vec<&str> = catalog["songPlatforms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["value"].as_str().unwrap())
        .collect();
    assert!(!platforms.contains(&"bilibili"));
    // 改选一个合法平台后即恢复正常。
    let revision = catalog["revision"].as_u64().unwrap();
    let body = json!({"baseRevision":revision,"items":[],"defaultSongSource":"kugou"}).to_string();
    let saved = http_post_json(address, "/commands/policy", &body, None);
    assert_eq!(saved.status_line, "HTTP/1.1 200 OK", "{}", saved.body);
    let updated: Value =
        serde_json::from_str(&http_get(address, "/commands/catalog", None).body).unwrap();
    assert_eq!(updated["defaultSongSource"], "kugou");
    assert_eq!(updated["defaultSongSourceSelectable"], true);
    server.shutdown().unwrap();
}

#[test]
fn default_song_source_only_save_rejects_unknown_platforms_and_stale_revisions() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();
    let catalog: Value =
        serde_json::from_str(&http_get(address, "/commands/catalog", None).body).unwrap();
    let revision = catalog["revision"].as_u64().unwrap();
    let body = json!({"baseRevision":revision,"items":[],"defaultSongSource":"kugou"}).to_string();
    let saved = http_post_json(address, "/commands/policy", &body, None);
    assert_eq!(saved.status_line, "HTTP/1.1 200 OK", "{}", saved.body);
    assert_eq!(
        serde_json::from_str::<Value>(&saved.body).unwrap()["ok"],
        true
    );
    assert_eq!(
        state
            .live_configs
            .snapshot()
            .command_access
            .default_song_source
            .as_deref(),
        Some("kugou")
    );
    let stale = http_post_json(address, "/commands/policy", &body, None);
    assert_eq!(
        serde_json::from_str::<Value>(&stale.body).unwrap()["code"],
        "config_conflict"
    );
    let revision = state
        .config_store
        .lock()
        .unwrap()
        .current_revision()
        .unwrap();
    for source in ["all", "unknown"] {
        let invalid =
            json!({"baseRevision":revision,"items":[],"defaultSongSource":source}).to_string();
        let response = http_post_json(address, "/commands/policy", &invalid, None);
        assert_ne!(
            response.status_line, "HTTP/1.1 200 OK",
            "{source}: {}",
            response.body
        );
    }
    for id in ["@未知点歌", "@点歌", "@搜索", "@QQ搜索", "@AI搜索"] {
        let invalid = json!({"baseRevision":revision,"items":[{"id":id,"enabled":true,"minimumRole":"user"}]}).to_string();
        let response = http_post_json(address, "/commands/policy", &invalid, None);
        assert_ne!(
            response.status_line, "HTTP/1.1 200 OK",
            "{id}: {}",
            response.body
        );
    }
    assert_eq!(
        state
            .config_store
            .lock()
            .unwrap()
            .current_revision()
            .unwrap(),
        revision
    );
    assert_eq!(
        state
            .live_configs
            .snapshot()
            .command_access
            .default_song_source
            .as_deref(),
        Some("kugou")
    );
    server.shutdown().unwrap();
}

#[test]
fn command_replies_http_roundtrip_preserves_order_mute_partial_updates_and_conflicts() {
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");
    let address = server.local_addr();

    let initial: Value =
        serde_json::from_str(&http_get(address, "/commands/replies", None).body).unwrap();
    // 目录顺序跟随回复归属表（点歌 → 播放 → 大厅 → 娱乐 → 管理），
    // 不再按旧的手写清单从帮助开始。
    let help = initial["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "@帮助")
        .expect("帮助命令仍在回复目录中");
    // 合并后不再有 orderedBatch：所有命令都是"一个模板、文案可含换行"。
    assert!(help.get("orderedBatch").is_none());
    assert_eq!(help["replies"][0]["key"], "help.song_request");
    let initial_volume = initial["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "@音量")
        .unwrap();
    assert_eq!(initial_volume["replies"][0]["key"], "playback.volume.set");

    let revision = initial["revision"].as_u64().unwrap();
    // 帮助文案改成多行：一行发一条消息，保存后仍是同一条配置。
    let save = json!({"baseRevision":revision,"commands":[
        {"id":"@帮助","replies":[
            {"key":"help.song_request","text":"第一行帮助\n第二行帮助"}
        ]},
        {"id":"@娱乐帮助","replies":[]},
        {"id":"@歌单帮助","replies":[
            {"key":"help.playlist","text":"歌单帮助已更新"}
        ]},
        {"id":"@大厅检测","replies":[{"key":"hall.current","text":"大厅 {大厅名}{后缀}"}]},
        {"id":"@大厅时间","replies":[{"key":"hall.time.remaining","text":"还剩{剩余分钟}分"}]},
        {"id":"@下一首","replies":[{"key":"playback.next.pool_fallback","text":"池续播 {关键词}"}]},
        {"id":"@删除","replies":[{"key":"playback.delete.removed.pool_fallback","text":"删除后续播 {关键词}"}]},
        {"id":"#塔罗牌帮助","replies":[
            {"key":"tarot.help","text":"抽牌\n重抽\n解读"}
        ]},
        {"id":"#海龟汤","replies":[
            {"key":"turtle_soup.start.failed","text":"开局错误：{原因}"},
            {"key":"turtle_soup.status","text":"{阶段} / {秒数}s {人数} {提问数}"},
            {"key":"turtle_soup.end.failed","text":"结束错误：{原因}"}
        ]},
        {"id":"@音量","replies":[{"key":"playback.volume.set","text":"音量调整完成：{音量}"}]}
    ]})
    .to_string();
    let saved = http_post_json(address, "/commands/replies", &save, None);
    assert_eq!(saved.status_line, "HTTP/1.1 200 OK", "{}", saved.body);
    let result: Value = serde_json::from_str(&saved.body).unwrap();
    assert_eq!(result["revision"], revision + 1);
    let after: Value =
        serde_json::from_str(&http_get(address, "/commands/replies", None).body).unwrap();

    let help_after = after["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "@帮助")
        .unwrap();
    assert_eq!(help_after["replies"][0]["key"], "help.song_request");
    assert_eq!(help_after["replies"][0]["text"], "第一行帮助\n第二行帮助");
    assert_eq!(help_after["replies"].as_array().unwrap().len(), 1);

    let volume = after["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "@音量")
        .unwrap();
    assert_eq!(volume["replies"][0]["text"], "音量调整完成：{音量}");

    // 整条静音仍然生效：存空列表。
    let mute =
        json!({"baseRevision":revision+1,"commands":[{"id":"@娱乐帮助","replies":[]}]}).to_string();
    assert_eq!(
        http_post_json(address, "/commands/replies", &mute, None).status_line,
        "HTTP/1.1 200 OK"
    );

    // 版本冲突必须被拒绝。
    let stale = http_post_json(address, "/commands/replies", &save, None);
    assert_eq!(
        serde_json::from_str::<Value>(&stale.body).unwrap()["code"],
        "reply_conflict"
    );

    // 未知变量必须被拒绝。
    let invalid = json!({"baseRevision":revision+2,"commands":[{"id":"@帮助","replies":[{"key":"help.song_request","text":"未知变量 {不存在的变量}"}]}]}).to_string();
    assert_ne!(
        http_post_json(address, "/commands/replies", &invalid, None).status_line,
        "HTTP/1.1 200 OK"
    );

    server.shutdown().unwrap();
}

#[test]
fn commands_catalog_route_never_mutates_config_even_when_posted_to() {
    // 本程序的方法网关只强制"写接口必须用 POST"，并不禁止对只读接口发 POST
    // （见 protocol.rs 的 method guard）。因此这里断言的重点不是"拒绝 POST"，
    // 而是"无论用哪种方法都不会产生副作用、返回的都是同一份目录"。
    let mut state = test_state();
    let server = start_test_http_server(&mut state, "");

    let revision_before = state
        .config_store
        .lock()
        .unwrap()
        .current_revision()
        .unwrap();

    let get_response = http_get(server.local_addr(), "/commands/catalog", None);
    assert_eq!(get_response.status_line, "HTTP/1.1 200 OK");

    let post_response = http_post(server.local_addr(), "/commands/catalog", None);
    assert_eq!(
        post_response.status_line, "HTTP/1.1 200 OK",
        "只读路由对 POST 也返回目录，但绝不写库"
    );

    // 关键不变量：读目录不能改动配置修订号。
    let revision_after = state
        .config_store
        .lock()
        .unwrap()
        .current_revision()
        .unwrap();
    assert_eq!(
        revision_before, revision_after,
        "读取命令目录不得改动配置修订号"
    );
    assert_eq!(
        get_response.body, post_response.body,
        "两种方法应返回同一份目录"
    );

    server.shutdown().expect("shutdown HTTP server");
}

mod memory_route_tests {
    use super::{body_route_spec, route_spec};

    /// 回归：记忆接口必须真的挂在路由表上。
    ///
    /// 曾经处理器写好了、面板也接好了，但两张路由表都漏了注册，
    /// 结果线上访问一律 404「未知接口」——单测全绿也发现不了。
    #[test]
    fn memory_endpoints_are_registered() {
        for path in ["/ai/memory/actors", "/ai/memory/actor", "/ai/memory/hall"] {
            assert!(route_spec(path).is_some(), "GET {path} 未注册");
        }
        for path in [
            "/ai/memory/forget-actor",
            "/ai/memory/delete-fact",
            "/ai/memory/forget-hall",
        ] {
            assert!(body_route_spec(path).is_some(), "POST {path} 未注册");
        }
    }

    /// 只读接口不能声明成 mutating，否则会被写保护拦掉。
    #[test]
    fn memory_read_endpoints_are_not_mutating() {
        for path in ["/ai/memory/actors", "/ai/memory/actor", "/ai/memory/hall"] {
            let spec = route_spec(path).expect("已注册");
            assert!(!spec.mutating, "{path} 应为只读");
            assert!(spec.json, "{path} 应返回 JSON");
        }
    }
}

/// 路由级回归（决策 5-a）：真实 HTTP 请求打到 `/debug/ui-catalogue`，
/// 响应体不得出现 `image=` / `save=` 指定的路径或 `os error`。
///
/// helper 级用例只能证明 helper 没拼错误原文；真正会泄漏的地方是路由把它
/// 交给 `AppError` 再经 `protocol.rs` 渲染成响应体。这里走完整链路。
///
/// `save=` 分支用「父目录存在但目标本身是个目录」制造真实的 EISDIR：
/// `parent.is_dir()` 那道校验会放行，`image::save` 必然失败。
mod debug_image_error_route_tests {
    use super::{http_get, start_test_http_server, test_state};

    #[test]
    fn catalogue_image_errors_do_not_leak_paths_over_real_http() {
        let mut state = test_state();
        let server = start_test_http_server(&mut state, "secret");
        let address = server.local_addr();

        let missing = http_get(
            address,
            "/debug/ui-catalogue?image=/nonexistent/secret-probe/frame.png",
            Some("secret"),
        );
        assert!(
            missing.status_line.contains("404"),
            "文件不存在应按 404 报，实际 {}",
            missing.status_line
        );
        assert!(
            !missing.body.contains("/nonexistent")
                && !missing.body.contains("secret-probe")
                && !missing.body.contains("os error")
                && !missing.body.contains("No such file"),
            "响应体不得回传路径或错误原文：{}",
            missing.body
        );

        // save= 写失败：必须**先真的读到图**才会走到 save 分支，
        // 所以这里先落一张真 PNG，再把 save 指向一个同名目录（真实 EISDIR）：
        // `parent.is_dir()` 校验会放行，`image::save` 必然失败。
        let root = std::env::temp_dir().join(format!("debug-save-probe-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create probe root");
        let source = root.join("source.png");
        image::DynamicImage::ImageLuma8(image::GrayImage::new(2, 2))
            .save(&source)
            .expect("write source png");
        let blocked_target = root.join("blocked.png");
        std::fs::create_dir(&blocked_target).expect("create dir at target path");
        let body = http_get(
            address,
            &format!(
                "/debug/ui-catalogue?image={}&save={}",
                source.display(),
                blocked_target.display()
            ),
            Some("secret"),
        );
        assert!(
            body.status_line.contains("500"),
            "写盘失败应是 500，实际 {}：{}",
            body.status_line,
            body.body
        );
        assert!(
            !body.body.contains("debug-save-probe")
                && !body.body.contains("os error")
                && !body.body.contains("No such file")
                && !body.body.contains("Is a directory"),
            "save= 失败不得回传路径或 errcode：{}",
            body.body
        );
        let _ = std::fs::remove_dir_all(&root);
        server.shutdown().expect("shutdown HTTP server");
    }

    /// `/debug/ui-state?image=` 走同一个出口，不能只有 catalogue 那条被覆盖。
    #[test]
    fn ui_state_image_errors_do_not_leak_paths_over_real_http() {
        let mut state = test_state();
        let server = start_test_http_server(&mut state, "secret");
        let response = http_get(
            server.local_addr(),
            "/debug/ui-state?image=/nonexistent/secret-state/frame.png",
            Some("secret"),
        );
        assert!(
            response.status_line.contains("404"),
            "文件不存在应按 404 报，实际 {}",
            response.status_line
        );
        assert!(
            !response.body.contains("/nonexistent")
                && !response.body.contains("secret-state")
                && !response.body.contains("os error"),
            "响应体不得回传路径或错误原文：{}",
            response.body
        );
        server.shutdown().expect("shutdown HTTP server");
    }
}

mod ai_trace_route_tests {
    use super::{
        ai_trace_entry_route, ai_trace_route, http_get, route_spec, start_test_http_server,
        test_state,
    };

    /// 面板要读的两条路由必须真的登记在 ROUTES 里，并且是只读。
    #[test]
    fn trace_endpoints_are_registered_read_only() {
        for path in ["/ai/trace", "/ai/trace/entry"] {
            let spec = route_spec(path).unwrap_or_else(|| panic!("GET {path} 未注册"));
            assert!(!spec.mutating, "{path} 应为只读");
            assert!(spec.json, "{path} 应返回 JSON");
        }
    }

    /// 真实 HTTP 链路：面板拿到的是 JSON，而不是 404 或 HTML。
    #[test]
    fn trace_endpoints_serve_json_over_real_http() {
        let mut state = test_state();
        let server = start_test_http_server(&mut state, "");

        let response = http_get(server.local_addr(), "/ai/trace", None);
        assert_eq!(response.status_line, "HTTP/1.1 200 OK");
        let value: serde_json::Value =
            serde_json::from_str(&response.body).expect("列表必须是 JSON");
        assert!(value["entries"].is_array());
        assert!(value["stats"].is_object());
        assert!(value["capacity"].as_u64().unwrap_or(0) > 0);

        let missing = http_get(server.local_addr(), "/ai/trace/entry?id=999999", None);
        assert!(
            missing.status_line.contains("404"),
            "滚出内存的条目应返回 404，实际 {}",
            missing.status_line
        );
        server.shutdown().expect("shutdown HTTP server");
    }

    #[test]
    fn trace_route_returns_list_and_validates_entry_id() {
        let state = test_state();
        let list = ai_trace_route(&[], &state).expect("列表接口应成功");
        assert!(list.contains("\"entries\""), "列表必须带 entries 字段");
        assert!(list.contains("\"stats\""), "列表必须带汇总字段");

        let error = ai_trace_entry_route(&[], &state).expect_err("缺少 id");
        assert_eq!(error.status, 400, "{}", error.message);
        let error =
            ai_trace_entry_route(&[("id".into(), "abc".into())], &state).expect_err("非法 id");
        assert_eq!(error.status, 400, "{}", error.message);
        let error = ai_trace_entry_route(&[("id".into(), "999999".into())], &state)
            .expect_err("不存在的 id");
        assert_eq!(error.status, 404, "{}", error.message);
    }
}
