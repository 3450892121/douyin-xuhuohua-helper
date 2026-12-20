use super::*;
use regex::Regex;
use std::{collections::BTreeSet, path::Path};

const HTML: &str = include_str!("../ui/index.html");
const JS: &str = include_str!("../ui/app.js");
const BRIDGE: &str = include_str!("../ui/tauri-bridge.js");
const IPC_METHODS: [&str; 21] = [
    "addAccount",
    "clearSendHistory",
    "detectLogin",
    "ensureLogin",
    "extractQr",
    "generateTask",
    "getAccountState",
    "getAutoStart",
    "getConfig",
    "getSendHistory",
    "hideDouyin",
    "logout",
    "parseFriends",
    "removeAccount",
    "renameAccount",
    "saveConfig",
    "saveTargets",
    "sendNow",
    "sendTestEmail",
    "setActiveAccount",
    "showDouyin",
];
const UI_EVENTS: [&str; 10] = [
    "backList",
    "enterChat",
    "friends",
    "log",
    "loginState",
    "netState",
    "progress",
    "qr",
    "qrFailed",
    "sendResult",
];

#[test]
fn window_bounds_close_behavior_and_gpu_args() {
    assert!(!should_exit("tray", false));
    assert!(!should_exit("", false));
    assert!(should_exit("exit", false));
    assert!(should_exit("tray", true));
    let b = Bounds::load(&json!({"x":-1200,"y":10,"width":1080,"height":760,"maximized":true}));
    assert_eq!(
        (b.x, b.y, b.width, b.height, b.maximized),
        (Some(-1200), Some(10), 1080, 760, true)
    );
    for bad in [
        Value::Null,
        json!({"width":1079,"height":920}),
        json!({"width":1280,"height":759,"maximized":true}),
    ] {
        let b = Bounds::load(&bad);
        assert_eq!(
            (b.x, b.y, b.width, b.height, b.maximized),
            (None, None, 1280, 920, false)
        );
    }
    assert_eq!(gpu_arguments(OsString::new()), "--disable-gpu");
    let extra =
        gpu_arguments("--some-flag=\"argument with spaces\" --disable-gpu-compositing".into());
    assert_eq!(
        extra,
        "--some-flag=\"argument with spaces\" --disable-gpu-compositing --disable-gpu"
    );
    assert_eq!(gpu_arguments(extra.clone()), extra);
}

#[test]
fn tray_replay_and_listener_registration_have_no_gap_or_duplicates() {
    let mut state = UiEvents::default();
    let log = |i| json!({"type":"log","level":"warn","message":format!("log-{i}")});
    for i in 0..302 {
        assert!(!state.push(&log(i)));
    }
    let qr = json!({"type":"qr","accountId":"a","image":"test","text":""});
    assert!(!state.push(&qr));
    state.delivery = Delivery::Loading(vec![]);
    assert!(!state.push(&qr));
    let evt = json!({"type":"loginState","accountId":"a","loggedIn":true});
    assert!(!state.push(&evt));
    assert!(!state.push(&log(302)));
    let snapshot = state.subscribe();
    assert_eq!(snapshot["logs"].as_array().unwrap().len(), 300);
    assert_eq!(snapshot["logs"][0]["message"], "log-3");
    assert_eq!(snapshot["logs"][299]["message"], "log-302");
    assert_eq!(snapshot["logs"][299]["level"], "warn");
    assert_eq!(snapshot["logs"][299]["time"].as_str().unwrap().len(), 8);
    assert_eq!(snapshot["pendingEvents"], json!([evt]));
    assert!(state.push(&log(303)));
    assert!(state.push(&evt));
    assert_eq!(state.subscribe()["pendingEvents"], json!([]));
}

#[test]
fn reopened_ui_filters_qr_by_current_login_even_without_a_queued_login_event() {
    let (_dir, rt) = runtime::fixture();
    rt.observed_login("a", true, false);
    rt.observed_login("b", false, false);
    let mut state = UiEvents::default();
    let _frame = state.begin_load();
    let qr = |id| json!({"type":"qr","accountId":id,"image":"fixture"});
    let other = json!({"type":"friends","accountId":"a","list":[]});
    for event in [qr("a"), qr("b"), other.clone()] {
        assert!(!state.push(&event));
    }
    let mut snapshot = state.subscribe();
    filter_login_replay(&mut snapshot, &rt);
    assert_eq!(snapshot["pendingEvents"], json!([qr("b"), other]));
}

#[tokio::test(start_paused = true)]
async fn first_frame_waits_for_render_or_timeout_and_cancels_on_close() {
    let mut events = UiEvents::default();
    let mut first = events.begin_load();
    events.subscribe();
    assert_eq!(
        first.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    events.rendered();
    events.rendered();
    assert_eq!(wait_for_frame(first).await, FirstFrame::Rendered);
    let closed = events.begin_load();
    events.close();
    let next = events.begin_load();
    assert_eq!(wait_for_frame(closed).await, FirstFrame::Closed);
    let start = tokio::time::Instant::now();
    assert_eq!(wait_for_frame(next).await, FirstFrame::Timeout);
    assert_eq!(start.elapsed(), Duration::from_millis(1500));
    events.rendered(); // late acknowledgement must not trigger another show
    assert!(events.first_frame.is_none());
}

#[tokio::test]
async fn bundled_assets_versions_csp_and_least_privilege() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let conf: Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(version, "1.0.0");
    let (_dir, rt) = runtime::fixture();
    assert_eq!(
        rt.invoke("getConfig", json!({})).await["appVersion"],
        version
    );
    assert_eq!(conf["version"], version);
    assert_eq!(conf["productName"], TITLE);
    assert_eq!(conf["identifier"], "com.douyin.xuhuohua.helper");
    assert_eq!(env!("CARGO_BIN_NAME"), "XHHelper");
    assert!(HTML.contains(&format!(r#"name="app-version" content="v{version}""#)));
    let refs = Regex::new(r#"<(?:script|link)\b[^>]*(?:src|href)="([^"]+)""#).unwrap();
    let names: Vec<_> = refs
        .captures_iter(HTML)
        .map(|m| m.get(1).unwrap().as_str())
        .collect();
    assert_eq!(names, ["app.css", "tauri-bridge.js", "app.js"]);
    for file in names {
        assert!(root.join("ui").join(file).metadata().unwrap().len() > 0);
    }
    let css = fs::read_to_string(root.join("ui/app.css")).unwrap();
    assert!(!css.trim().is_empty());
    assert!(!css.contains("http://") && !css.contains("https://"));
    for file in ["tray.png", "icon.png"] {
        assert_eq!(
            fs::read(root.join("ui").join(file)).unwrap(),
            fs::read(root.join("icons").join(file)).unwrap()
        );
    }
    for file in ["app.ico", "tray.png", "icon.png"] {
        let path = format!("icons/{file}");
        assert!(conf["bundle"]["icon"]
            .as_array()
            .unwrap()
            .contains(&json!(path)));
        assert!(root.join(&path).metadata().unwrap().len() > 0);
    }
    let csp = conf["app"]["security"]["csp"].as_str().unwrap();
    assert!(HTML.contains(csp));
    for rule in [
        "script-src 'self'",
        "style-src 'self' 'unsafe-inline'",
        "img-src 'self' data: https:",
        "object-src 'none'",
        "base-uri 'none'",
        "form-action 'none'",
        "connect-src ipc: http://ipc.localhost",
    ] {
        assert!(csp.split("; ").any(|s| s == rule));
    }
    let cap: Value = serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
    assert_eq!(cap["windows"], json!(["main"]));
    assert!(cap.get("remote").is_none());
    assert_eq!(
        cap["permissions"],
        json!([
            "allow-ui-invoke",
            "core:event:allow-listen",
            "core:event:allow-unlisten"
        ])
    );
    assert!(include_str!("../permissions/ui.toml").contains(r#"commands.allow = ["ui_invoke"]"#));
    assert!(include_str!("main.rs").contains("generate_handler![ui_invoke]"));
}

fn names<'a>(source: &'a str, pattern: &str) -> BTreeSet<&'a str> {
    Regex::new(pattern)
        .unwrap()
        .captures_iter(source)
        .map(|m| m.get(1).unwrap().as_str())
        .collect()
}

#[test]
fn portable_files_and_startup_sequence() {
    let guide = include_str!("../portable/使用说明.txt");
    assert!(guide.contains(concat!("v", env!("CARGO_PKG_VERSION"))));
    assert!(guide.contains(r"%APPDATA%\douyin-xuhuohua-helper"));
    assert!(!guide.contains(r":\Users\"));
    assert!(!guide.contains("启动续火花助手.bat"));

    let init = JS
        .split_once("async function init() {")
        .unwrap()
        .1
        .split_once("\n}")
        .unwrap()
        .0;
    let mut rest = init;
    for step in [
        "await window.dsx.invoke('getConfig')",
        "renderAccounts()",
        "renderConfig()",
        "await refreshAccountState()",
        "requestAnimationFrame(() => requestAnimationFrame(() => window.dsx.invoke('uiReady')))",
    ] {
        rest = rest
            .split_once(step)
            .unwrap_or_else(|| panic!("missing or out of order: {step}"))
            .1;
    }
    assert_eq!(JS.matches("invoke('uiReady')").count(), 1);
}

#[test]
fn bridge_and_original_ipc_inventory() {
    for part in [
        "window.dsx",
        "invoke, onEvent",
        "window.__TAURI__.core.invoke('ui_invoke', { method, args: args || {} })",
        "event.listen('dsx-ui'",
        "event.payload",
        "queue.push",
        "invoke('getRecentLogs')",
    ] {
        assert!(BRIDGE.contains(part), "{part}");
    }
    assert!(HTML.contains(r#"id="lowMemoryMode" checked"#));
    for part in [
        "window.dsx.onEvent(handleEvent)",
        "config.smtpPassUndecryptable === true && !config.smtpPass",
        "config.lowMemoryMode !== false",
        "config.lowMemoryMode = el('lowMemoryMode').checked",
        "r.history",
    ] {
        assert!(JS.contains(part), "{part}");
    }
    let all: BTreeSet<&str> = IPC_METHODS.into_iter().collect();
    assert_eq!(all.len(), 21);
    let mut calls = names(JS, r"dsx\.invoke\('(\w+)'");
    assert!(calls.remove("uiReady"));
    assert_eq!(
        all.difference(&calls).copied().collect::<Vec<_>>(),
        ["detectLogin", "hideDouyin"]
    );
    assert!(calls.is_subset(&all), "unexpected calls: {:?}", calls.difference(&all).collect::<Vec<_>>());
    let commands = include_str!("runtime/commands.rs")
        .split_once("#[cfg(test)]")
        .unwrap()
        .0;
    for name in all.into_iter().chain(["uiReady"]) {
        assert!(commands.contains(&format!("\"{name}\"")), "missing {name}");
    }
    let events: BTreeSet<&str> = UI_EVENTS.into_iter().collect();
    assert_eq!(events.len(), 10);
    let sent = concat!(
        include_str!("main.rs"),
        include_str!("runtime/mod.rs"),
        include_str!("douyin_webview.rs"),
        include_str!("douyin_webview/control.rs"),
        include_str!("douyin_webview/native.rs")
    );
    for name in &events {
        assert!(
            sent.contains(&format!(r#""type":"{name}""#)),
            "missing {name}"
        );
    }
    let consumed = names(JS, r"case '(\w+)'");
    assert_eq!(
        events.difference(&consumed).copied().collect::<Vec<_>>(),
        ["backList"]
    );
}

#[test]
fn b3_no_system_browser_import_in_assets_runtime_or_configuration() {
    fn scan(path: &Path) {
        if path.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                scan(&entry.unwrap().path());
            }
            return;
        }
        if path.ends_with("ui_tests.rs")
            || matches!(
                path.extension().and_then(|v| v.to_str()),
                Some("png" | "ico")
            )
        {
            return;
        }
        let code = fs::read_to_string(path).unwrap().to_lowercase();
        for forbidden in [
            "importbrowserlogin",
            "importprogress",
            "browser-import",
            "从浏览器导入",
            "btnimportbrowser",
            "remote-debugging-port",
            "devtoolsactiveport",
            "devtoolsprotocol",
            "local state",
            "network/cookies",
            "user data\\default",
            "chrome/user data",
            "edge/user data",
        ] {
            assert!(!code.contains(forbidden), "{path:?} contains {forbidden}");
        }
    }
    for path in [
        "src",
        "ui",
        "capabilities",
        "permissions",
        "tauri.conf.json",
        "Cargo.toml",
        "build.rs",
    ] {
        scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join(path));
    }
}
