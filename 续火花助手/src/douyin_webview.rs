mod control;
mod native;
pub use control::*;
#[cfg(test)]
pub(crate) use native::LOGIN_REGION;

use crate::{
    log_line,
    nav_guard::{Message, Rate},
    runtime::{logging::bridge_log, runtime, LoginAction, LoginState},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tokio::{
    sync::oneshot,
    time::{sleep, timeout, Instant},
};
use uuid::Uuid;

const AUTO: &str = include_str!("../inject/douyin_auto.js");
// The upstream IIFE schedules this fallback when injected after load. Our explicit
// init runs after qr_poll, so suppress only the fallback in the in-memory copy.
const LATE_INIT: &str = "setTimeout(function () { init(location.href); }, 200);";
// Only adapt the non-chat signals in the embedded copy. The chat page keeps its
// conversation-based login check, including the boot grace period.
const HOME_PATCHES: &[(&str, &str)] = &[
    (
        r#"var qrImgs = document.querySelectorAll('canvas, img[src*="qrcode"], img, div[class*="qrcode"], div[class*="QRCode"], div[class*="qr-code"]');"#,
        r#"var qrImgs = document.querySelectorAll('img[src*="qrcode" i], img[alt*="二维码"], [class*="qrcode" i], [class*="qr-code" i], [role="dialog"] canvas, [class*="login" i] canvas, [class*="passport" i] canvas');"#,
    ),
    (
        r#"var modals = document.querySelectorAll('div[role="dialog"], .login-modal, [class*="login-wrap"], [class*="LoginModal"], [class*="login--modal"]');"#,
        r#"var modals = document.querySelectorAll('[role="dialog"], dialog[open], [class*="login-modal" i], [class*="login-wrap" i], [class*="LoginModal" i], [class*="login--modal" i]');"#,
    ),
    (
        "            if (!m || m.offsetParent === null) continue;",
        r#"            if (!visibleLoginElement(m)) continue;
            if (/login/i.test(m.className) || /扫码|登录|登錄|Log in/i.test(m.innerText)) return true;"#,
    ),
    (
        r#"          var btns = document.querySelectorAll('button, a, div[role="button"]');"#,
        r#"          var btns = document.querySelectorAll('button, a, [role="button"], [data-e2e="login-button"]');"#,
    ),
    (
        "t === 'Log in') && btns[i].offsetParent !== null",
        "t === 'Log in') && visibleLoginElement(btns[i])",
    ),
    (
        "            if (el.offsetParent === null) continue;",
        "            if (!visibleLoginElement(el)) continue;",
    ),
    (
        "          var items = queryChatListItems();",
        "          var items = findConversationWrapper() && queryChatListItems();",
    ),
    (
        r#"var avatars = document.querySelectorAll('img[src*="p3-pc-sign"], img[src*="douyinpic"], img[src*="aweme-avatar"], [class*="avatar-img"], [class*="Avatar"] img');"#,
        r#"var avatars = document.querySelectorAll('img[src*="p3-pc-sign"], img[src*="douyinpic.com" i], img[src*="byteimg.com" i], img[src*="huoshanimg.com" i], img[src*="aweme-avatar"], [data-e2e="user-avatar"], [data-e2e="user-avatar"] img, [class*="avatar-img" i], [class*="avatar" i] img');"#,
    ),
    (
        "            if (el && el.offsetParent !== null) {",
        "            if (visibleLoginElement(el)) {",
    ),
    (
        "if (box.width > 20 && box.height > 20) return true;",
        r#"if (box.top >= 0 && box.top < 120 && box.width >= 20 && box.width <= 80 &&
                  box.height >= 20 && box.height <= 80 &&
                  !el.closest('article, [data-e2e*="feed-item" i], [data-e2e*="author" i], [data-e2e*="video" i]')) return true;"#,
    ),
];

// Match the single top-level function in the embedded IIFE. Keep the original
// script intact on a missing/ambiguous anchor and fail --self-check in that case.
const SPARK: &str = include_str!("douyin_webview/spark.js");
const SPARK_HEADER: &str = "function hasSparkMark(itemEl) {";
// Pin the full upstream body, allowing only the checkout's CRLF/LF difference.
const SPARK_ORIGINAL: &str = r#"function hasSparkMark(itemEl) {
    if (!itemEl) return false;
    try {
      var text = itemEl.innerText || itemEl.textContent || '';
      if (/🔥|火花|⚡/.test(text)) return true;
      var els = itemEl.querySelectorAll('img, svg');
      for (var i = 0; i < els.length; i++) {
        var el = els[i];
        var ssrc = (el.currentSrc || el.src || '').toLowerCase();
        var scls = (el.getAttribute('class') || '') + ' ' + (el.getAttribute('aria-label') || '');
        // URL 里的 'huo' 太短：douyinpic 随机 hash 撞上即误判有火花，URL 侧只认更具体的 huohua；
        // class/aria-label 是人工命名，保留宽松匹配
        if (/fire|spark|flame|huohua/.test(ssrc) || /fire|spark|flame|huo/.test(scls)) return true;
      }
      return false;
    } catch (e) { return false; }
  }"#;

#[cfg(test)]
pub fn spark_fixture() -> String {
    let auto = patched_auto();
    let start = auto.find(SPARK_HEADER).unwrap();
    let function = &auto[start..start + SPARK.trim().len()];
    assert_eq!(function, SPARK.trim());
    format!(
        "(() => {{\n{function}\n{}\n}})()",
        include_str!("douyin_webview/spark_cases.js")
    )
}

fn spark_function(source: &str) -> Option<&str> {
    let mut starts = source.match_indices(SPARK_HEADER);
    let body = &source[starts.next()?.0..];
    if starts.next().is_some() {
        return None;
    }
    let end = body.find("\n  }")? + "\n  }".len();
    let function = &body[..end];
    function
        .lines()
        .eq(SPARK_ORIGINAL.lines())
        .then_some(function)
}

fn patched_auto() -> String {
    let mut script = AUTO.replacen(LATE_INIT, "", 1);
    if let Some(old) = spark_function(AUTO) {
        script = script.replacen(old, SPARK.trim(), 1);
    }
    for &(old, new) in HOME_PATCHES {
        if let Some(start) = script.find(old) {
            script.replace_range(start..start + old.len(), new);
        }
    }
    script
}

const QR: &str = include_str!("../inject/qr_poll.js");
const SEND: &str = include_str!("../inject/send_msg.js");
const SHIM: &str = include_str!("../inject/android-bridge-shim.js");
const ACTIONS: &str = include_str!("bridge.js");
fn chat_url() -> &'static str {
    CHAT
}
fn home_url() -> &'static str {
    "https://www.douyin.com/"
}
fn on_chat(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.path() == "/chat" || u.path().starts_with("/chat/"))
}
const CHAT: &str = "https://www.douyin.com/chat";
const SEND_TIMEOUT: Duration = Duration::from_secs(45);
type Reply<T = ()> = Result<T, String>;
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub fn scripts_ok() -> bool {
    [SHIM, AUTO, QR, SEND, ACTIONS]
        .iter()
        .all(|s| !s.trim().is_empty())
        && SHIM.contains("onSendResult")
        && AUTO.contains("parseFriendList")
        && spark_function(AUTO).is_some()
        && SPARK.matches(SPARK_HEADER).count() == 1
        && patched_auto().matches(SPARK.trim()).count() == 1
        && HOME_PATCHES
            .iter()
            .all(|(old, _)| AUTO.matches(old).count() == 1)
        && QR.contains("__dsxQrPollBusy")
        && SEND.contains("__sendAttemptId")
}

// Bind the original 15-method shim to a private adapter, without exposing dsxHost on the page.
fn injection(doc: &str) -> String {
    format!(
        r#"(() => {{
        if (self !== top || location.protocol !== 'https:' || !/(^|\.)douyin\.com$/i.test(location.hostname)) return false;
        if (window.__dshDocument === {doc}) return true;
        let qrReports = 0;
        const post = ({{ name, args }}) => {{
            if (name === 'qr') qrReports++;
            // Requested parses have a correlated promise result. Ignore the duplicate shim callback.
            if (name === 'friendList' && window.__dshReading) return;
            window.chrome.webview.postMessage(JSON.stringify({{ name, args }}));
        }};
        const bridge = (function(window) {{
            {SHIM}
            return window.AndroidBridge;
        }})({{dsxHost: {{send: post}}}});
        window.AndroidBridge = bridge;
        window.__dshDocument = {doc};
        // Fixed-position login prompts and avatars can have a null offsetParent.
        const visibleLoginElement = el => {{
            const box = el.getBoundingClientRect();
            if (!box.width || !box.height) return false;
            const style = getComputedStyle(el);
            return style.visibility === 'visible' && style.opacity !== '0';
        }};
        {auto}
        {QR}
        {ACTIONS}
        window.DouyinAuto && window.DouyinAuto.init(location.href);
        return true;
    }})()"#,
        doc = json!(doc),
        auto = patched_auto()
    )
}

#[derive(Debug)]
pub struct SendResult {
    pub ok: bool,
    pub detail: String,
    pub retryable: bool,
}
struct ReadRequest {
    key: String,
    tx: oneshot::Sender<Reply<Option<usize>>>,
}
struct Pending {
    attempt: String,
    tx: oneshot::Sender<SendResult>,
}

#[derive(Default)]
struct AccountWebviewState {
    generation: Uuid,
    navigation: Option<u64>,
    document: Option<String>,
    rate: Rate,
    pending: Option<Pending>,
    parsing: Option<ReadRequest>,
    login_state: LoginState,
    login_check: bool,
    last_nav: Option<(&'static str, Instant)>,
    offline: Option<i64>,
    offline_navigation: bool,
    redact: String,
    ready: bool,
    visible: bool,
    login: Option<bool>,
    has_qr: bool,
}

impl AccountWebviewState {
    fn logged_in(&self) -> bool {
        self.login == Some(true) || (self.login_state.on_chat && self.login_state.chat_go_once)
    }

    fn can_preview(&self, doc: &str) -> bool {
        self.visible
            && self.ready
            && self.document.as_deref() == Some(doc)
            && !self.login_state.on_chat
            && !self.has_qr
            && !self.logged_in()
    }

    fn finish(&mut self, attempt: &str, result: SendResult) -> bool {
        if self.pending.as_ref().is_some_and(|p| p.attempt == attempt) {
            return self.pending.take().unwrap().tx.send(result).is_ok();
        }
        false
    }

    fn accept(&mut self, msg: &Message) -> Option<()> {
        let a = &msg.args;
        if matches!(msg.name.as_str(), "qr" | "qrFailed") && self.logged_in() {
            self.has_qr = false;
            return None;
        }
        if !self.rate.accepts(a) {
            return None;
        }
        match msg.name.as_str() {
            "qr" => {
                self.has_qr = a[0].as_str().is_some_and(|s| !s.is_empty());
            }
            "sendResult2" => {
                let ok = a[0].as_bool()?;
                let matched = self.finish(
                    a[2].as_str()?,
                    SendResult {
                        ok,
                        detail: a[1].as_str()?.into(),
                        retryable: a[3].as_bool()?,
                    },
                );
                return matched.then_some(());
            }
            _ => (),
        }
        Some(())
    }
}

#[derive(Default)]
pub struct Accounts {
    map: Mutex<HashMap<String, AccountWebviewState>>,
    // Tauri window creation dispatches to the UI thread. Never hold the map across these calls.
    lifecycle: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
struct Session {
    app: AppHandle,
    id: String,
    generation: Uuid,
}
impl Session {
    fn with<T>(&self, f: impl FnOnce(&mut AccountWebviewState) -> T) -> Option<T> {
        let accounts = self.app.state::<Accounts>();
        let mut map = accounts.map.lock().unwrap();
        map.get_mut(&self.id)
            .filter(|s| s.generation == self.generation)
            .map(f)
    }
    fn log(&self, line: &str) {
        log_line(&self.app, &format!("[{}] {line}", self.id));
    }
    fn dispatch(&self, msg: Message) {
        let rt = runtime(&self.app);
        if !rt.active(&self.id) {
            return;
        }
        let a = &msg.args;
        if msg.name == "loginState" {
            if self.with(|st| st.rate.accepts(a)) == Some(true) {
                self.observe(a[0] == true)
            }
            return;
        }
        let Some(Some(_)) = self.with(|st| st.accept(&msg)) else {
            return;
        };
        let id = &self.id;
        let event = match msg.name.as_str() {
            "friendList" | "parseResult" => {
                let requested = msg.name == "parseResult";
                let Some(request) = self.with(|st| {
                    if requested && st.parsing.as_ref().is_some_and(|p| a[1] == p.key) {
                        st.parsing.take()
                    } else {
                        None
                    }
                }) else {
                    return;
                };
                if requested && request.is_none() {
                    return;
                }
                let raw = a[0].as_str().unwrap_or_default();
                let rows: Vec<Value> = serde_json::from_str(raw).unwrap_or_default();
                let list =
                    douyin_xuhuohua_helper::core::friends::guard_friend_list(&rows, Some(raw));
                if let Some(warn) = list.warn {
                    if list.friends.is_empty() {
                        // Keep the payload diagnostics on disk without reporting a transient failure in the UI.
                        rt.logs.app("warn", &warn);
                    } else {
                        rt.log("warn", &warn)
                    }
                }
                if list.friends.is_empty() {
                    if let Some(req) = request {
                        let _ = req.tx.send(Ok(None));
                    }
                    return;
                }
                let result = rt.cache_list(id, &list.friends);

                if let Some(req) = request {
                    let _ = req.tx.send(result.clone().map(Some));
                }
                let Ok(n) = result else { return };
                self.log(&format!("好友解析完成 {n} 条"));
                Value::Null
            }
            "log" | "error" => {
                let level = if msg.name == "error" {
                    "error"
                } else {
                    a[0].as_str().unwrap_or("info")
                };
                let raw = a[1].as_str().unwrap_or_default();
                let line = self
                    .with(|st| {
                        if st.redact.is_empty() {
                            raw.into()
                        } else {
                            raw.replace(&st.redact, "[已隐藏]")
                        }
                    })
                    .unwrap_or_default();
                if let Some((level, line)) = bridge_log(level, &line) {
                    rt.log(level, &format!("[douyin] {line}"));
                }
                return;
            }
            "qr" => json!({"type":"qr","image":a[0],"text":a[1]}),
            "qrFailed" => {
                rt.log(
                    "warn",
                    &format!("二维码获取失败: {}", a[0].as_str().unwrap_or_default()),
                );
                json!({"type":"qrFailed"})
            }
            "progress" => {
                json!({"type":"progress","index":a[0],"total":a[1],"nickname":a[2],"stage":a[3]})
            }
            "enterChat" => json!({"type":"enterChat","ok":a[0],"nickname":a[1],"message":a[2]}),
            "backList" => json!({"type":"backList","ok":a[0],"message":a[1]}),
            "sendResult" => json!({"type":"sendResult","ok":a[0],"nickname":a[1],"text":a[2]}),
            "pageReady" => {
                self.log("页面就绪");
                Value::Null
            }
            _ => Value::Null,
        };
        if !event.is_null() {
            rt.emit(id, event)
        }
    }
    fn remove(&self) {
        let accounts = self.app.state::<Accounts>();
        let mut map = accounts.map.lock().unwrap();
        if map
            .get(&self.id)
            .is_some_and(|st| st.generation == self.generation)
        {
            map.remove(&self.id); // dropping a pending sender wakes only this account's waiter
            drop(map);
            self.log("窗口已销毁，保留登录分区");
        }
    }
}

pub fn label(id: &str) -> Reply<String> {
    if id.is_empty()
        || id.len() > 48
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err("账号标识无效".into());
    }
    Ok(format!("douyin-{id}"))
}

fn current(app: &AppHandle, id: &str) -> Reply<(Session, WebviewWindow)> {
    let win = app
        .get_webview_window(&label(id)?)
        .ok_or("请先打开抖音页")?;
    let generation = app
        .state::<Accounts>()
        .map
        .lock()
        .unwrap()
        .get(id)
        .ok_or("分区窗口尚未就绪")?
        .generation;
    Ok((
        Session {
            app: app.clone(),
            id: id.into(),
            generation,
        },
        win,
    ))
}

fn visibility(s: &Session, win: &WebviewWindow, show: bool) -> Reply {
    if show && !cfg!(test) {
        crate::foreground(win).map_err(err)?;
    } else {
        win.hide().map_err(err)?;
    }
    s.with(|state| state.visible = show);
    s.log(if show {
        "窗口已显示"
    } else {
        "窗口已隐藏，WebView2 仍在运行"
    });
    if !show {
        runtime(&s.app).schedule_idle_reclaim(&s.id)
    }
    Ok(())
}

async fn ensure(app: &AppHandle, id: &str, show: bool) -> Reply<(Session, WebviewWindow)> {
    let name = label(id)?;
    let accounts = app.state::<Accounts>();
    let _lock = accounts.lifecycle.lock().await;
    let rt = runtime(app);
    if crate::is_exiting(app) || !rt.active(id) {
        return Err("账号正在清理".into());
    }
    rt.cancel_idle(id);
    if app.get_webview_window(&name).is_some() {
        let (s, win) = current(app, id)?;
        if s.with(|st| st.offline.is_some()) == Some(true) {
            native::offline(&win, s.clone(), false).await?;
            s.nav_to(&win, chat_url(), "恢复联网").await?;
        }
        if show {
            visibility(&s, &win, true)?;
        }
        return Ok((s, win));
    }
    let s = Session {
        app: app.clone(),
        id: id.into(),
        generation: Uuid::new_v4(),
    };
    // Start blank and hidden so no external page runs before all native guards are installed.
    let win = WebviewWindowBuilder::new(
        app,
        name,
        WebviewUrl::External("about:blank".parse().unwrap()),
    )
    .title(format!("抖音 · {id}"))
    .inner_size(960., 720.)
    .visible(false)
    .data_directory(rt.paths.partition(id)?)
    .on_download(|_, _| false)
    .build()
    .map_err(err)?;
    let previously_logged_in = rt.login(id) == Some(true);
    accounts.map.lock().unwrap().insert(
        id.into(),
        AccountWebviewState {
            generation: s.generation,
            login_state: LoginState {
                chat_go_once: previously_logged_in,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let hook = s.clone();
    win.on_window_event(move |event| match event {
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            if let Ok((_, w)) = current(&hook.app, &hook.id) {
                if let Err(e) = visibility(&hook, &w, false) {
                    hook.log(&e);
                }
            }
        }
        WindowEvent::Destroyed => hook.remove(),
        _ => (),
    });
    if let Err(e) = native::install(&win, s.clone()).await {
        s.log(&format!("WARN 原生防护初始化失败 {e}"));
        destroy_window(&s, &win).await?;
        return Err(e);
    }
    if let Err(e) = s.nav_to(&win, chat_url(), "独立分区已创建").await {
        destroy_window(&s, &win).await?;
        return Err(e);
    }
    if show {
        visibility(&s, &win, true)?;
    }
    Ok((s, win))
}

pub async fn hide_douyin(app: AppHandle, account_id: String) -> Reply {
    let accounts = app.state::<Accounts>();
    let _lock = accounts.lifecycle.lock().await;
    let (s, win) = current(&app, &account_id)?;
    visibility(&s, &win, false)
}

// Tauri may return from destroy() before the main thread unregisters the label.
// Keep the lifecycle lock until the old window really disappears.
async fn destroy_window(s: &Session, win: &WebviewWindow) -> Reply {
    win.destroy().map_err(err)?;
    s.remove();
    timeout(Duration::from_secs(5), async {
        while s.app.get_webview_window(win.label()).is_some() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| "等待窗口销毁超时".into())
}
async fn destroy(app: &AppHandle, id: &str) -> Reply {
    if app.get_webview_window(&label(id)?).is_some() {
        let (s, win) = current(app, id)?;
        if s.with(|st| st.offline.is_some()) == Some(true) {
            native::offline(&win, s.clone(), false).await?
        }
        destroy_window(&s, &win).await?;
    }
    Ok(())
}

pub async fn destroy_douyin(app: AppHandle, account_id: String) -> Reply {
    let accounts = app.state::<Accounts>();
    let _lock = accounts.lifecycle.lock().await;
    destroy(&app, &account_id).await
}

pub async fn destroy_all_douyin(app: AppHandle) -> Reply {
    let accounts = app.state::<Accounts>();
    let _lock = accounts.lifecycle.lock().await;
    let ids: Vec<_> = accounts.map.lock().unwrap().keys().cloned().collect();
    let mut result = Ok(());
    for id in ids {
        if let Err(e) = destroy(&app, &id).await {
            result = Err(e);
        }
    }
    result
}

fn send_code(doc: &str, attempt: &str, deadline: u128, name: &str, id: &str, text: &str) -> String {
    format!(
        r#"(() => {{
        if (self !== top || location.protocol !== 'https:' || !/(^|\.)douyin\.com$/i.test(location.hostname)
            || !/^\/chat(?:\/|$)/.test(location.pathname)
            || window.__dshDocument !== {} || !window.AndroidBridge || Date.now() >= {}) return false;
        window.__sendAttemptId={};
        window.__sendDeadline={};
        window.__sendName={};
        window.__sendId={};
        window.__sendText={};
        // The upstream editor debug print can contain the entire message.
        const console = {{ log() {{}} }};
        {SEND}
        return true;
    }})()"#,
        json!(doc),
        deadline,
        json!(attempt),
        deadline,
        json!(name),
        json!(id),
        json!(text)
    )
}

pub async fn send_one(
    app: &AppHandle,
    account_id: &str,
    nickname: &str,
    text: &str,
    id: &str,
) -> Reply<SendResult> {
    if text.trim().is_empty() || text.encode_utf16().count() > crate::nav_guard::BRIDGE_MAX_ARG_LEN
    {
        return Err("请输入有效文案".into());
    }
    let (s, win) = current(app, account_id)?;
    let start = Instant::now();
    let deadline = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(err)?
        .as_millis()
        + SEND_TIMEOUT.as_millis();
    let attempt = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    let doc = s
        .with(|st| -> Reply<_> {
            if st.pending.is_some() {
                return Err("该账号正在发送，请勿重复点击".into());
            }
            if !st.ready || !st.login_state.on_chat || st.login != Some(true) {
                return Err("请先确认抖音页已登录".into());
            }
            let doc = st.document.clone().ok_or("抖音页面未就绪")?;
            st.redact = text.into();
            st.pending = Some(Pending {
                attempt: attempt.clone(),
                tx,
            });
            Ok(doc)
        })
        .ok_or("窗口已销毁")?
        .inspect_err(|e| s.log(&format!("WARN {e}")))?;
    let code = send_code(&doc, &attempt, deadline, nickname, id, text);
    s.log("发送 1 条，等待回执");
    let callback = s.clone();
    let key = attempt.clone();
    if let Err(e) = win.eval_with_callback(code, move |accepted| {
        if accepted != "true" {
            callback.with(|st| {
                st.finish(
                    &key,
                    SendResult {
                        ok: false,
                        detail: "发送脚本未执行完成，请核对聊天记录".into(),
                        retryable: false,
                    },
                )
            });
        }
    }) {
        s.with(|st| {
            st.pending.take();
        });
        return Err(err(e));
    }
    match timeout(SEND_TIMEOUT.saturating_sub(start.elapsed()), rx).await {
        Ok(Ok(result)) => {
            runtime(app).emit(account_id,json!({"type":"sendResult","ok":result.ok,"nickname":nickname,"text":result.detail}));
            Ok(result)
        }
        Ok(Err(_)) => Err("窗口已销毁或页面已跳转，结果未知，请核对聊天记录".into()),
        Err(_) => {
            let accounts = app.state::<Accounts>();
            let _lock = accounts.lifecycle.lock().await;
            if s.with(|st| st.pending.as_ref().is_some_and(|p| p.attempt == attempt)) == Some(true)
            {
                if let Err(e) = destroy_window(&s, &win).await {
                    s.log(&format!("WARN 销毁失败 {e}"));
                    s.with(|st| st.pending = None);
                }
            }
            s.log("WARN 发送 45 秒超时，结果未知，不自动重试");
            Err("发送超时，结果未知，请核对聊天记录".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_qr_is_discarded_after_login_or_confirmed_chat() {
        let qr = Message {
            name: "qr".into(),
            args: vec![json!("image"), json!("")],
        };
        let mut st = AccountWebviewState::default();
        assert!(st.accept(&qr).is_some() && st.has_qr);
        st.login = Some(true);
        assert!(st.accept(&qr).is_none() && !st.has_qr);
        st.login = None;
        st.has_qr = true;
        st.login_state.on_chat = true;
        st.login_state.chat_go_once = true;
        assert!(st.accept(&qr).is_none() && !st.has_qr);
        st.login_state.chat_go_once = false;
        assert!(st.accept(&qr).is_some() && st.has_qr);
    }

    #[test]
    fn preview_requires_same_visible_ready_logged_out_document_without_dom_qr() {
        let mut st = AccountWebviewState {
            visible: true,
            ready: true,
            document: Some("doc".into()),
            ..Default::default()
        };
        assert!(st.can_preview("doc"));
        assert!(!st.can_preview("other"));
        st.has_qr = true;
        assert!(!st.can_preview("doc"));
        st.has_qr = false;
        st.visible = false;
        assert!(!st.can_preview("doc"));
        st.visible = true;
        st.login = Some(true);
        assert!(!st.can_preview("doc"));
    }
    #[test]
    fn partition_names_are_safe_and_distinct() {
        assert_ne!(label("acct-1").unwrap(), label("acct-2").unwrap());
        for id in ["", "..", "x/y", "x\\z", "a:", "ACCT-1", "a.", "x "] {
            assert!(label(id).is_err());
        }
    }
    #[test]
    fn injection_order_and_safe_literals() {
        assert!(scripts_ok());
        let js = injection("doc");
        let auto = patched_auto();
        assert_eq!(AUTO.matches(LATE_INIT).count(), 1);
        assert!(!js.contains(LATE_INIT));
        assert!(js.find(SHIM).unwrap() < js.find(&auto).unwrap());
        assert!(js.find(&auto).unwrap() < js.find(QR).unwrap());
        assert!(js.rfind("window.DouyinAuto.init") > js.find(QR));
        assert!(!js.contains("window.__sendAttemptId="));
        let text = "\";\nthrow 42; //";
        let send = send_code("doc", "attempt", 45000, "N", "abc", text);
        assert!(send.contains(&format!("window.__sendText={};", json!(text))));
        assert!(send.contains(SEND));
        assert!(!send.contains(text));
    }
    #[test]
    fn spark_patch_requires_one_exact_function_and_reaches_injection() {
        let old = spark_function(AUTO).unwrap();
        assert_eq!(AUTO.matches(old).count(), 1);
        assert!(spark_function(&AUTO.replace(SPARK_HEADER, "function changed() {")).is_none());
        assert!(spark_function(&old.replace("el.currentSrc", "el.src")).is_none());
        assert!(spark_function(SPARK_ORIGINAL).is_some());
        assert!(spark_function(&format!("{AUTO}\n{old}")).is_none());
        let js = injection("spark");
        assert!(!js.contains(old));
        assert_eq!(js.matches(SPARK_HEADER).count(), 1);
        assert_eq!(js.matches(SPARK.trim()).count(), 1);
    }
    #[test]
    fn home_patches_match_once_and_reach_the_injected_script() {
        let js = injection("home");
        for &(old, new) in HOME_PATCHES {
            assert_eq!(AUTO.matches(old).count(), 1, "original: {old}");
            assert!(!js.contains(old), "unpatched: {old}");
            assert_eq!(js.matches(new).count(), 1, "replacement: {new}");
        }
        assert!(on_chat("https://www.douyin.com/chat?foo=1"));
        assert!(on_chat("https://www.douyin.com/chat/123"));
        assert!(!on_chat("https://www.douyin.com/chatroom"));
    }
    #[test]
    fn mismatched_and_late_results_do_not_wake_sender() {
        let mut st = AccountWebviewState::default();
        let (tx, mut rx) = oneshot::channel();
        st.pending = Some(Pending {
            attempt: "right".into(),
            tx,
        });
        let reply = |id| Message {
            name: "sendResult2".into(),
            args: vec![json!(true), json!("ok"), json!(id), json!(false)],
        };
        assert!(st.accept(&reply("wrong")).is_none());
        assert!(rx.try_recv().is_err());
        assert!(st.accept(&reply("right")).is_some());
        assert!(rx.try_recv().unwrap().ok);
        assert!(st.accept(&reply("right")).is_none());
    }
    #[test]
    fn empty_list_preserves_previous_rows_in_memory_and_cache() {
        use douyin_xuhuohua_helper::core::friends::{guard_friend_list, load_cached_friends};
        let (_dir, rt) = crate::runtime::fixture();
        for data in [r#"[{"nickname":"A"}]"#, "[]"] {
            let rows: Vec<Value> = serde_json::from_str(data).unwrap();
            let list = guard_friend_list(&rows, Some(data));
            let result = rt.cache_list("a", &list.friends);
            assert_eq!(result.is_ok(), data != "[]");
        }
        assert_eq!(rt.rows("a").len(), 1);
        assert_eq!(load_cached_friends(&rt.paths.data, "a").len(), 1);
        // The IPC roundtrip test also checks actual logout / remove cleanup.
    }
}
