#![windows_subsystem = "windows"]

mod douyin_webview;
mod mem_stats;
mod nav_guard;
mod runtime;
mod target;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod ui_tests;
use runtime::{
    commands::ui_invoke,
    logging::{Logs, Paths},
    runtime,
    single_instance::{Action, Instance},
    Runtime,
};
#[cfg(test)]
mod webview_tests;

use douyin_webview::{destroy_all_douyin, Accounts};
use douyin_xuhuohua_helper::core::config;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    ffi::OsString,
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, RunEvent, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    WindowEvent,
};
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
};

const TITLE: &str = "抖音续火花助手";
const MIN_WIDTH: u32 = 1080;
const MIN_HEIGHT: u32 = 760;

#[derive(Default)]
struct Desktop {
    events: Mutex<UiEvents>,
    bounds: Mutex<Bounds>,
    exiting: AtomicBool,
    lifecycle: tokio::sync::Mutex<()>,
}

#[derive(Default)]
enum Delivery {
    #[default]
    Closed,
    Loading(Vec<Value>),
    Listening,
}

#[derive(Default)]
struct UiEvents {
    logs: VecDeque<Value>,
    delivery: Delivery,
    first_frame: Option<tokio::sync::oneshot::Sender<()>>,
}
impl UiEvents {
    fn begin_load(&mut self) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.first_frame = Some(tx);
        self.delivery = Delivery::Loading(Vec::new());
        rx
    }

    fn rendered(&mut self) {
        if let Some(tx) = self.first_frame.take() {
            let _ = tx.send(());
        }
    }

    fn close(&mut self) {
        self.first_frame = None;
        self.delivery = Delivery::Closed;
    }

    fn push(&mut self, event: &Value) -> bool {
        if event["type"] == "log" {
            if self.logs.len() == 300 {
                self.logs.pop_front();
            }
            let mut entry = event.clone();
            entry["time"] = json!(chrono::Local::now().format("%T").to_string());
            self.logs.push_back(entry);
        }
        match &mut self.delivery {
            Delivery::Closed => false,
            Delivery::Loading(queue) => {
                if event["type"] == "loginState" && event["loggedIn"] == true {
                    queue.retain(|e| !is_qr_event(e) || e["accountId"] != event["accountId"]);
                }
                if event["type"] != "log" {
                    queue.push(event.clone());
                }
                false
            }
            Delivery::Listening => true,
        }
    }

    // Atomically switch to live delivery only after JS confirms listen() has resolved.
    fn subscribe(&mut self) -> Value {
        let pending = match &mut self.delivery {
            Delivery::Loading(events) => std::mem::take(events),
            _ => Vec::new(),
        };
        self.delivery = Delivery::Listening;
        json!({"logs":self.logs,"pendingEvents":pending})
    }
}
fn is_qr_event(event: &Value) -> bool {
    matches!(event["type"].as_str(), Some("qr" | "qrFailed"))
}
fn filter_login_replay(snapshot: &mut Value, rt: &Runtime) {
    if let Some(events) = snapshot["pendingEvents"].as_array_mut() {
        events.retain(|e| {
            !is_qr_event(e)
                || e["accountId"]
                    .as_str()
                    .is_some_and(|id| rt.login(id) != Some(true))
        });
    }
}
fn recent_logs(app: &AppHandle) -> Value {
    let mut snapshot = app.state::<Desktop>().events.lock().unwrap().subscribe();
    // Read account state after releasing the event queue lock. Login may predate begin_load().
    filter_login_replay(&mut snapshot, &runtime(app));
    snapshot
}
fn ui_ready(app: &AppHandle) {
    app.state::<Desktop>().events.lock().unwrap().rendered()
}

#[derive(Debug, PartialEq, Eq)]
enum FirstFrame {
    Rendered,
    Timeout,
    Closed,
}
async fn wait_for_frame(rx: tokio::sync::oneshot::Receiver<()>) -> FirstFrame {
    match tokio::time::timeout(Duration::from_millis(1500), rx).await {
        Ok(Ok(())) => FirstFrame::Rendered,
        Err(_) => FirstFrame::Timeout,
        Ok(Err(_)) => FirstFrame::Closed,
    }
}

fn emit_main(app: &AppHandle, event: Value) {
    let live = app.state::<Desktop>().events.lock().unwrap().push(&event);
    if live {
        let _ = app.emit_to("main", "dsx-ui", event);
    }
}

fn log_line(app: &AppHandle, msg: &str) {
    let level = if msg.contains("WARN ") {
        "warn"
    } else {
        "info"
    };
    log_event(app, level, msg)
}
fn log_event(app: &AppHandle, level: &str, msg: &str) {
    let clean: String = msg.chars().filter(|c| !c.is_control()).take(1700).collect();
    runtime(app).logs.app(level, &clean);
    emit_main(app, json!({"type":"log","level":level,"message":clean}));
}

fn record(app: &AppHandle) {
    match mem_stats::snapshot() {
        Ok(s) => log_line(app, &format!("内存 {}", s.summary())),
        Err(e) => log_line(app, &format!("WARN 采样失败 {e}")),
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
struct Bounds {
    x: Option<i32>,
    y: Option<i32>,
    width: u32,
    height: u32,
    #[serde(default)]
    maximized: bool,
}
impl Default for Bounds {
    fn default() -> Self {
        Self::load(&Value::Null)
    }
}
impl Bounds {
    fn load(value: &Value) -> Self {
        serde_json::from_value::<Self>(value.clone())
            .ok()
            .filter(|b| b.width >= MIN_WIDTH && b.height >= MIN_HEIGHT)
            .unwrap_or(Self {
                x: None,
                y: None,
                width: 1280,
                height: 920,
                maximized: false,
            })
    }

    // Store logical pixels. Keep the last restored rectangle while maximized or minimized.
    fn capture(&mut self, win: &WebviewWindow) -> tauri::Result<()> {
        if win.is_minimized()? {
            return Ok(());
        }
        self.maximized = win.is_maximized()?;
        if !self.maximized {
            let scale = win.scale_factor()?;
            let pos = win.outer_position()?.to_logical::<i32>(scale);
            let size = win.inner_size()?.to_logical::<u32>(scale);
            if size.width >= MIN_WIDTH && size.height >= MIN_HEIGHT {
                self.x = Some(pos.x);
                self.y = Some(pos.y);
                self.width = size.width;
                self.height = size.height;
            }
        }
        Ok(())
    }
}

fn foreground(win: &WebviewWindow) -> tauri::Result<()> {
    win.show()?;
    if win.is_minimized()? {
        win.unminimize()?;
    }
    win.set_always_on_top(true)?;
    let result = win.set_focus();
    let reset = win.set_always_on_top(false);
    result.and(reset)
}

fn open_ui(app: &AppHandle) -> tauri::Result<()> {
    if is_exiting(app) {
        return Ok(());
    }
    if let Some(win) = app.get_webview_window("main") {
        // A second tray click must not reveal a window still loading.
        if cfg!(test) || !win.is_visible()? {
            return Ok(());
        }
        return foreground(&win);
    }
    let rt = runtime(app);
    let b = Bounds::load(&rt.cfg().win_bounds);
    let builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title(TITLE)
        .data_directory(rt.paths.partitions.join("ui"))
        .background_color(tauri::window::Color(243, 245, 248, 255))
        .visible(false)
        .inner_size(b.width.into(), b.height.into())
        .min_inner_size(MIN_WIDTH.into(), MIN_HEIGHT.into())
        .maximized(b.maximized)
        .on_navigation(|u| {
            u.scheme() == "http"
                && u.host_str() == Some("tauri.localhost")
                && u.port().is_none()
                && matches!(u.path(), "/" | "/index.html")
        })
        .on_download(|_, _| false);
    let builder = match (b.x, b.y) {
        (Some(x), Some(y)) => builder.position(x.into(), y.into()),
        _ => builder.center(),
    };
    #[cfg(test)]
    let builder = builder.initialization_script(webview_tests::DIAGNOSTICS);
    let state = app.state::<Desktop>();
    // Arm before build: the page may finish both IPC reads before build returns.
    let first_frame = state.events.lock().unwrap().begin_load();
    let win = builder.build().inspect_err(|_| {
        state.events.lock().unwrap().close();
    })?;
    let handle = app.clone();
    *state.bounds.lock().unwrap() = b;
    win.on_window_event(move |event| match event {
        WindowEvent::Moved(_) | WindowEvent::Resized(_) => {
            if let Some(win) = handle.get_webview_window("main") {
                let mut saved = *handle.state::<Desktop>().bounds.lock().unwrap();
                if saved.capture(&win).is_ok() {
                    *handle.state::<Desktop>().bounds.lock().unwrap() = saved;
                }
            }
        }
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            request_close(&handle, false);
        }
        WindowEvent::Destroyed => {
            handle.state::<Desktop>().events.lock().unwrap().close();
            if !is_exiting(&handle) {
                log_line(&handle, "主界面已销毁，托盘常驻");
            }
        }
        _ => (),
    });
    tauri::async_runtime::spawn(async move {
        let app = win.app_handle();
        match wait_for_frame(first_frame).await {
            FirstFrame::Closed => return,
            FirstFrame::Timeout => log_line(app, "WARN 主界面加载超时，尝试显示窗口"),
            FirstFrame::Rendered => {}
        }
        if is_exiting(app) {
            return;
        }
        #[cfg(test)]
        webview_tests::capture_before_show(&win).await;
        if !cfg!(test) {
            if let Err(e) = foreground(&win) {
                log_line(app, &format!("WARN 无法显示主界面 {e}"));
                return;
            }
        }
        log_line(app, "主界面已打开");
    });
    Ok(())
}

fn is_exiting(app: &AppHandle) -> bool {
    app.state::<Desktop>().exiting.load(Ordering::SeqCst)
}

fn should_exit(behavior: &str, explicit_exit: bool) -> bool {
    explicit_exit || behavior == "exit"
}

// Closing the native window bypasses the form's 400ms debounce. Only wait during close,
// and only for changes already scheduled by the UI (never save an untouched form).
async fn flush_ui(win: &WebviewWindow) -> bool {
    if win
        .eval(
            r#"
        window.__dsxFlushed = typeof flushConfigSave !== 'function';
        if (!window.__dsxFlushed) flushConfigSave().then(r => {
          window.__dsxFlushed = r && r.ok ? true : 'failed';
        });
    "#,
        )
        .is_err()
    {
        return false;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            if win
                .eval_with_callback("window.__dsxFlushed", move |value| {
                    let _ = tx.send(value);
                })
                .is_err()
            {
                return false;
            }
            match rx.recv().await.as_deref() {
                Some("true") => return true,
                Some("false") => tokio::time::sleep(Duration::from_millis(25)).await,
                _ => return false,
            }
        }
    })
    .await
    .unwrap_or(false)
}

fn request_close(app: &AppHandle, explicit_exit: bool) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<Desktop>();
        let _lock = state.lifecycle.lock().await;
        if is_exiting(&app) {
            return;
        }
        let rt = runtime(&app);
        let ui = app.get_webview_window("main");
        if let Some(win) = &ui {
            if !flush_ui(win).await {
                rt.log(
                    "warn",
                    "未能确认界面保存完成，窗口位置将基于已保存的配置写入",
                );
            }
            let mut b = *state.bounds.lock().unwrap();
            if let Err(e) = b.capture(win) {
                rt.log("warn", &format!("读取窗口位置失败，使用上次的位置 {e}"));
            }
            if let Err(e) = rt.save_win_bounds(json!(b)).await {
                rt.log("warn", &format!("保存窗口位置失败 {e}"));
            }
        } else if !explicit_exit {
            return;
        }
        let exit = should_exit(&rt.cfg().close_behavior, explicit_exit);
        if exit {
            state.exiting.store(true, Ordering::SeqCst);
            if let Err(e) = destroy_all_douyin(app.clone()).await {
                rt.log("warn", &format!("关闭抖音窗口失败 {e}"));
            }
        }
        if let Some(win) = ui {
            if let Err(e) = win.destroy() {
                rt.log("warn", &format!("关闭主界面失败 {e}"));
            } else if !exit {
                // Prevent an immediate tray click from trying to focus a dying window.
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    while app.get_webview_window("main").is_some() {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await;
            }
        }
        if exit {
            app.exit(0);
        }
    });
}
fn restore(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<Desktop>();
        let _lock = state.lifecycle.lock().await;
        if let Err(e) = open_ui(&app) {
            log_line(&app, &format!("WARN 无法打开主界面 {e}"));
        }
    });
}

fn tray_action(app: &AppHandle, id: &str) {
    if is_exiting(app) {
        return;
    }
    match id {
        "open" => restore(app),
        "send" => {
            let rt = runtime(app);
            let id = rt.cfg().active_account_id;
            tauri::async_runtime::spawn(async move {
                if id.is_empty() {
                    rt.log("warn", "请先添加账号");
                    return;
                }
                let result = rt.run_send(&id, json!({}), "托盘立即续火花").await;
                if let Some(reason) = result["error"].as_str() {
                    rt.log("warn", &format!("托盘发送失败 {reason}"));
                }
            });
        }
        "memory" => record(app),
        "clear" => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = destroy_all_douyin(app.clone()).await {
                    log_line(&app, &format!("WARN {e}"));
                }
            });
        }
        "exit" => request_close(app, true),
        _ => (),
    }
}

fn tray(app: &AppHandle) -> tauri::Result<()> {
    let item = |id, text| MenuItem::with_id(app, id, text, true, None::<&str>);
    let open = item("open", "显示主界面")?;
    let send = item("send", "立即续火花（当前账号）")?;
    let memory = item("memory", "记录当前内存到日志")?;
    let clear = item("clear", "休眠后台抖音页（释放内存）")?;
    let exit = item("exit", "退出")?;
    let menu = Menu::with_items(app, &[&open, &send, &memory, &clear, &exit])?;
    TrayIconBuilder::new()
        .icon(Image::from_bytes(include_bytes!("../icons/tray.png"))?)
        .tooltip(TITLE)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| tray_action(app, event.id.as_ref()))
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            ) {
                restore(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

fn gpu_arguments(mut args: OsString) -> OsString {
    if !args
        .to_string_lossy()
        .split_ascii_whitespace()
        .any(|s| s == "--disable-gpu")
    {
        if !args.is_empty() {
            args.push(" ");
        }
        args.push("--disable-gpu");
    }
    args
}

fn self_check() -> Result<(), String> {
    use nav_guard::*;
    if !douyin_webview::scripts_ok()
        || !is_allowed_navigation_url("https://www.douyin.com/chat")
        || is_allowed_navigation_url("https://evil-douyin.com")
        || is_allowed_navigation_url("https://douyin.com.evil.example")
        || should_block_frame_navigation("https://captcha.example")
        || [
            "javascript:void(0)",
            "data:text/html,x",
            "bitbrowser:open",
            "bytedance://douyin.com",
            "about:srcdoc#x",
        ]
        .iter()
        .any(|url| !should_block_frame_navigation(url) || is_allowed_navigation_url(url))
        || ["about:blank", "about:srcdoc", "  ABOUT:SrcDoc\t"]
            .iter()
            .any(|url| should_block_frame_navigation(url) || is_allowed_navigation_url(url))
        || !valid_bridge_payload("loginState", &[json!(true)])
        || valid_bridge_payload("friendList", &[json!("[{}]")])
    {
        return Err("脚本或安全规则自检失败".into());
    }
    let s = mem_stats::snapshot().map_err(|e| e.to_string())?;
    if s.main.private_usage_mb <= 0. || s.main.working_set_mb <= 0. {
        return Err("内存读取失败".into());
    }
    println!(
        "自检通过 · v{} · PID {} · WorkingSet {:.2} MB · PrivateUsage {:.2} MB",
        env!("CARGO_PKG_VERSION"),
        s.pid,
        s.main.working_set_mb,
        s.main.private_usage_mb
    );
    Ok(())
}

fn main() {
    if std::env::args_os().any(|arg| arg == "--self-check") {
        unsafe {
            if GetStdHandle(STD_OUTPUT_HANDLE).is_err() {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
        if let Err(e) = self_check() {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    match launch() {
        Ok(0) => (),
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("启动失败 {e}");
            std::process::exit(1)
        }
    }
}

fn launch() -> Result<i32, Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let auto = args.iter().any(|v| v == "--auto");
    let hidden = args.iter().any(|v| v == "--hidden");
    let paths = Paths::parse(args)?;
    fs::create_dir_all(&paths.data)?;
    // This must precede Tauri startup and the first WebView2 environment.
    if config::load_config(&paths.data).disable_gpu {
        const KEY: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
        std::env::set_var(
            KEY,
            gpu_arguments(std::env::var_os(KEY).unwrap_or_default()),
        );
    }
    let instance = Instance::acquire(&paths.data)?;
    if !instance.primary {
        tauri::async_runtime::block_on(instance.signal(if auto {
            Action::Auto
        } else {
            Action::Show
        }))?;
        return Ok(0);
    }
    let logs = Arc::new(Logs::new(&paths.data));
    logs.install();
    let listener = tauri::async_runtime::block_on(async { instance.listener() })?;
    let app = builder()
        .setup(move |app| {
            let handle = app.handle().clone();
            let rt = Runtime::new(paths, logs, Some(handle.clone()));
            app.manage(rt.clone());
            let target = handle.clone();
            let relay = rt.clone();
            tauri::async_runtime::spawn(async move {
                let result = listener
                    .listen(move |command| match command {
                        Action::Show => restore(&target),
                        Action::Auto => {
                            let engine = runtime(&target);
                            tauri::async_runtime::spawn(async move {
                                engine.run_auto_batch().await;
                            });
                        }
                    })
                    .await;
                if let Err(e) = result {
                    relay.log("error", &format!("单实例管道异常 {e}"))
                }
            });
            if auto {
                tauri::async_runtime::spawn(async move {
                    rt.run_auto_batch().await;
                    request_close(&handle, true);
                });
            } else {
                tray(&handle)?;
                if !hidden {
                    open_ui(&handle)?;
                }
                tauri::async_runtime::spawn(async move {
                    rt.reschedule_all();
                    let config = rt.cfg();
                    if !config.low_memory_mode {
                        for a in config.accounts {
                            rt.start_account(&a.id)
                        }
                    }
                });
            }
            Ok(())
        })
        .build(tauri::generate_context!())?;
    let code = app.run_return(keep_tray);
    drop(instance);
    Ok(code)
}

fn builder() -> tauri::Builder<tauri::Wry> {
    tauri::Builder::default()
        .manage(Desktop::default())
        .manage(Accounts::default())
        .invoke_handler(tauri::generate_handler![ui_invoke])
}

fn keep_tray(app: &AppHandle, event: RunEvent) {
    if let RunEvent::ExitRequested { api, .. } = event {
        if !is_exiting(app) {
            api.prevent_exit();
        }
    }
}
