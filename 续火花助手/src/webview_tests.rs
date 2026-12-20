//! The default DOM test uses only the hidden local UI. The optional full lifecycle
//! test intercepts every request from both simulated accounts in memory.
use super::*;
use std::sync::atomic::AtomicUsize;
use tokio::time::{sleep, timeout};
#[cfg(feature = "webview-tests")]
use webview2_com::{
    Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, ICoreWebView2_2, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
    },
    WebResourceRequestedEventHandler,
};
#[cfg(feature = "webview-tests")]
use windows::{
    core::{w, Interface},
    Win32::UI::Shell::SHCreateMemStream,
};

#[cfg(feature = "webview-tests")]
static CHROME_HEADERS: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "webview-tests")]
pub fn offline_page(core: &ICoreWebView2) -> windows::core::Result<()> {
    // A random per-partition marker stands in for a login. No credential or network is involved.
    const HTML: &[u8] = br#"<!doctype html><meta charset=utf-8><title>Fixture</title>
    <script>
    if (self === top) {
    const marker = localStorage.marker ||= crypto.randomUUID();
    addEventListener('DOMContentLoaded', () => {
        const frame = document.createElement('iframe');
        frame.src = 'https://captcha.example.invalid/check';
        document.body.append(frame);
        const local = document.createElement('iframe');
        local.srcdoc = '<p>local fixture</p>';
        document.body.append(local);
    });
    window.chrome.webview.addEventListener("message", e => {
      if (e.data.action === "parse_friends") {
        window.DouyinAuto.parseFriendList = async () => {
          const result = JSON.stringify([{nickname:marker,hasSpark:true}]);
          if (window.emptyOnce) {
            const mode = window.emptyOnce;
            window.emptyOnce = null;
            if (mode === 'bridge') setTimeout(() => AndroidBridge.onFriendListParsed(result), 200);
            return '[]';
          }
          return result;
        };
      }
    });
    }
    </script><body>
    <div class="ConversationListWrapper">
      <div data-e2e="conversation-item" style="height:50px"><div class="Itemtitle">FixtureFriend</div></div>
      <div data-e2e="conversation-item" style="display:none"><div class="Itemtitle">FixtureFriend</div></div>
    </div>
    <div class="RightPanel">
      <h3>FixtureFriend</h3>
      <div class="componentsRightPanelnotHeaderArea">
        <div class="componentsRightPanelinputArea"><textarea></textarea><button>Send</button></div>
      </div>
    </div>
    <script>
    document.querySelector('button').onclick=()=>{
      const input=document.querySelector('textarea');
      if(!input.value)return;
      const msg=document.createElement('div');
      msg.className='MessageItemRightSelf';
      msg.appendChild(document.createElement('span')).textContent=input.value;
      input.value='';
      document.querySelector('.RightPanel').appendChild(msg);
    };
    </script></body>"#;
    unsafe {
        let env = core.cast::<ICoreWebView2_2>()?.Environment()?;
        core.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
        let mut token = 0;
        core.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let headers = args.Request()?.Headers()?;
                    let mut p = windows::core::PWSTR::null();
                    if headers.GetHeader(w!("Sec-CH-UA"), &mut p).is_ok() {
                        let brands = webview2_com::take_pwstr(p);
                        if brands.contains("Google Chrome") && !brands.contains("Microsoft Edge") {
                            CHROME_HEADERS.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    let body = SHCreateMemStream(Some(HTML)).unwrap();
                    let response = env.CreateWebResourceResponse(
                        &body,
                        200,
                        w!("OK"),
                        w!("Content-Type: text/html\r\nCache-Control: no-store"),
                    )?;
                    args.SetResponse(&response)?;
                }
                Ok(())
            })),
            &mut token,
        )
    }
}

async fn until(what: &str, f: impl Fn() -> bool) {
    timeout(Duration::from_secs(12), async {
        while !f() {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timeout: {what}"));
}

pub const DIAGNOSTICS: &str = r#"
window.issues = [];
addEventListener('securitypolicyviolation', e => issues.push('CSP '+e.violatedDirective+' '+e.blockedURI));
addEventListener('error', e => issues.push('JS '+e.message));
addEventListener('unhandledrejection', e => issues.push('Promise '+e.reason));
"#;

async fn evaluate(win: &WebviewWindow, expr: &str) -> Value {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    win.eval_with_callback(expr.to_owned(), move |s| {
        let _ = tx.send(s);
    })
    .unwrap();
    let result = timeout(Duration::from_secs(4), rx.recv())
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&result).unwrap_or(Value::Null)
}
async fn check_ui(win: &WebviewWindow, expr: &str) {
    for _ in 0..100 {
        if evaluate(win, expr).await == true {
            assert_eq!(evaluate(win, "window.issues").await, json!([]));
            return;
        }
        sleep(Duration::from_millis(80)).await;
    }
    panic!("UI condition: {expr}; {:?}", evaluate(win,
      "({errors:window.issues,title:document.title,log:document.querySelector('#logBox')?.textContent,version:document.querySelector('.ver')?.textContent})").await);
}

pub async fn capture_before_show(win: &WebviewWindow) {
    static OPENINGS: AtomicUsize = AtomicUsize::new(0);
    let n = OPENINGS.fetch_add(1, Ordering::SeqCst) + 1;
    assert!(!win.is_visible().unwrap());
    let ready = evaluate(
        win,
        r#"(() => ({
        version: document.querySelector('.ver')?.textContent,
        tabs: document.querySelectorAll('.acctTab').length,
        interval: el('intervalMs').value,
        cached: friends.length === 1 && el('friendBody').textContent.includes(friends[0].nickname),
        opacity: Array.from(document.querySelectorAll('.contentRow .panel'), p => getComputedStyle(p).opacity),
        selected: !!el('friendBody').querySelector('input:checked'),
        rows: el('friendBody').querySelectorAll('tr:not(.empty)').length
    }))()"#,
    )
    .await;
    assert_eq!(ready["version"], format!("v{}", env!("CARGO_PKG_VERSION")));
    assert_eq!(ready["opacity"], json!(["1", "1", "1"]));
    assert_eq!(ready["cached"], true);
    assert!(ready["rows"].as_u64().unwrap() > 0, "{ready}");
    if n == 1 {
        assert_eq!(ready["tabs"], 2);
        assert_eq!(ready["interval"], "3100");
        assert_eq!(ready["selected"], true);
    } else {
        assert_eq!(ready["tabs"], 1);
    }
    println!("Before show #{n}: {ready}");
    #[cfg(feature = "webview-tests")]
    render_fixture(win, &format!("fixture-ready-{n}.png")).await;
}

// Optional render artifact for this test's hidden, local fixture only.
#[cfg(feature = "webview-tests")]
async fn render_fixture(win: &WebviewWindow, name: &str) {
    if std::env::var_os("DSH_TEST_RENDER").is_none() {
        return;
    }
    assert_eq!(win.label(), "main");
    assert_eq!(win.url().unwrap().host_str(), Some("tauri.localhost"));
    assert!(!win.is_visible().unwrap());
    assert!(runtime(win.app_handle()).paths.isolated);
    use webview2_com::{
        CapturePreviewCompletedHandler,
        Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
    };
    use windows::Win32::System::Com::{STREAM_SEEK_END, STREAM_SEEK_SET};
    if !name.starts_with("fixture-ready-") {
        sleep(Duration::from_millis(600)).await;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    win.with_webview(move |wv| unsafe {
        let core = wv.controller().CoreWebView2().unwrap();
        let stream = SHCreateMemStream(None).unwrap();
        let copy = stream.clone();
        let done = CapturePreviewCompletedHandler::create(Box::new(move |status| {
            status?;
            let mut size = 0;
            copy.Seek(0, STREAM_SEEK_END, Some(&mut size))?;
            copy.Seek(0, STREAM_SEEK_SET, None)?;
            let mut bytes = vec![0; size as usize];
            copy.Read(bytes.as_mut_ptr().cast(), size as u32, None)
                .ok()?;
            let _ = tx.send(bytes);
            Ok(())
        }));
        core.CapturePreview(
            COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
            &stream,
            &done,
        )
        .unwrap();
    })
    .unwrap();
    let bytes = timeout(Duration::from_secs(5), rx).await.unwrap().unwrap();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/tmp")
        .join(env!("CARGO_PKG_VERSION"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), bytes).unwrap();
}

#[cfg(feature = "webview-tests")]
async fn marker(app: &AppHandle, id: &str) -> String {
    let rt = runtime(app);
    let args = json!({"accountId":id});
    let r = rt.invoke("parseFriends", args.clone()).await;
    assert_eq!(r, json!({"ok":true,"count":1}));
    let st = rt.invoke("getAccountState", args).await;
    assert_eq!(st["loggedIn"], true);
    assert_eq!(st["friends"][0]["hasSpark"], true);
    st["friends"][0]["nickname"].as_str().unwrap().to_owned()
}

// All navigation is intercepted by offline_page, including the avatar image URLs.
#[cfg(feature = "webview-tests")]
async fn logged_out_home(app: &AppHandle, win: &WebviewWindow) {
    win.navigate("https://www.douyin.com/".parse().unwrap())
        .unwrap();
    until("home", || win.url().unwrap().path() == "/").await;
    douyin_webview::ready(app, "acct-1").await.unwrap();
    assert_eq!(
        evaluate(
            win,
            r#"(() => {
        DouyinAuto.stopLoginChecker();
        document.body.innerHTML = '<button>登录</button>';
        return location.pathname;
    })()"#
        )
        .await,
        "/"
    );
    assert_eq!(
        runtime(app)
            .invoke("detectLogin", json!({"accountId":"acct-1"}))
            .await,
        json!({"loggedIn":false})
    );
}

#[cfg(feature = "webview-tests")]
async fn home_login_cases(app: &AppHandle, marker_before: &str) {
    let win = app.get_webview_window("douyin-acct-1").unwrap();
    let rt = runtime(app);
    let args = json!({"accountId":"acct-1"});
    assert_eq!(
        evaluate(
            &win,
            r#"document.querySelector('iframe[srcdoc]')?.contentDocument.body.innerText"#
        )
        .await,
        "local fixture"
    );
    logged_out_home(app, &win).await;
    let result = evaluate(&win, r#"(() => {
        document.body.innerHTML = '<header style="position:fixed;top:8px;right:8px"></header>' +
            '<img src="https://p3.douyinpic.com/cover" width="960" height="720">' +
            '<canvas width="960" height="720"></canvas>' +
            '<div role="listitem" style="height:60px">video</div>' +
            '<img src="https://p11.douyinpic.com/author" style="position:absolute;top:310px;width:40px;height:40px">' +
            '<article style="position:absolute;top:40px"><img data-e2e="user-avatar" width="40" height="40"></article>';
        const detect = () => DouyinAuto.detectLoginState();
        const header = document.querySelector('header');
        const states = {authorOnly:detect()};
        const size = el => [el.clientWidth, el.clientHeight];
        states.coverSize = size(document.querySelector('img'));
        states.playerSize = size(document.querySelector('canvas'));
        for (const host of ['p3.douyinpic.com','p11.douyinpic.com','p1.byteimg.com','p1.huoshanimg.com']) {
            header.innerHTML = '<img width="36" height="36" src="https://' + host + '/profile">';
            states[host] = detect();
        }
        header.innerHTML = '<div class="navAvatar"><img width="20" height="20"></div>';
        states.avatarClass = detect();
        header.innerHTML = '<img data-e2e="user-avatar" style="position:fixed;top:5px;right:8px;width:40px;height:40px">';
        states.avatarTag = detect();
        const prompt = document.createElement('div');
        document.body.append(prompt);
        prompt.innerHTML = '<div role="dialog">扫码登录<canvas width="200" height="200"></canvas></div>';
        const qr = prompt.querySelector('canvas').toDataURL();
        states.modal = detect();
        prompt.innerHTML = '<div class="passport"><canvas width="200" height="200"></canvas></div>';
        states.qrCanvas = detect();
        prompt.innerHTML = '<img alt="二维码" src="' + qr + '" width="200" height="200">';
        states.qrSize = size(prompt.firstChild);
        states.qrImage = detect();
        prompt.innerHTML = '<div role="dialog" style="position:fixed;top:0">短信登录</div>';
        states.sms = detect();
        prompt.innerHTML = '<button style="position:fixed;top:0">登录</button>';
        states.button = detect();
        prompt.hidden = true;
        states.hiddenButton = detect();
        prompt.hidden = false;
        prompt.innerHTML = '<div class="login-modal" style="height:0"></div>';
        states.emptyModal = detect();
        return states;
    })()"#).await;
    assert_eq!(
        result,
        json!({
            "authorOnly":false, "p3.douyinpic.com":true, "p11.douyinpic.com":true,
            "p1.byteimg.com":true, "p1.huoshanimg.com":true, "avatarClass":true, "avatarTag":true,
            "modal":false, "qrCanvas":false, "qrImage":false, "sms":false, "button":false,
            "hiddenButton":true, "emptyModal":true, "coverSize":[960,720], "playerSize":[960,720], "qrSize":[200,200]
        })
    );
    println!("WebView2 home login: {result}");
    // A live positive must override the stale false without waiting for the checker.
    assert_eq!(rt.login("acct-1"), Some(false));
    assert_eq!(
        rt.invoke("showDouyin", args.clone()).await,
        json!({"ok":true})
    );
    douyin_webview::ready(app, "acct-1").await.unwrap();
    assert_eq!(win.url().unwrap().path(), "/chat");
    assert!(!win.is_visible().unwrap());
    rt.invoke("hideDouyin", args.clone()).await;

    logged_out_home(app, &win).await;
    assert_eq!(
        rt.invoke("showDouyin", args.clone()).await,
        json!({"ok":true})
    );
    assert_eq!(win.url().unwrap().path(), "/");
    let ui = app.get_webview_window("main").unwrap();
    // A bare login button can prove logout, but it is never a screenshot target.
    win.eval("document.body.innerHTML = '<div role=button>Log in</div>'")
        .unwrap();
    ui.eval("window.forwarded = []").unwrap();
    assert_eq!(
        rt.invoke("extractQr", args.clone()).await,
        json!({"ok":true})
    );
    assert_eq!(
        evaluate(&ui, "!forwarded.some(e => e.type === 'qr' && e.image)").await,
        true
    );
    // Exercise native capture and DPI scaling on an unreadable card, without any real QR or form.
    win.eval(r#"document.body.innerHTML = '<div role="dialog" class="login-modal" style="position:absolute;left:40px;top:60px;width:240px;height:220px;background:#acf">扫码登录</div>'"#).unwrap();
    let expected = evaluate(&win, "[240 * devicePixelRatio, 220 * devicePixelRatio]").await;
    assert_eq!(
        rt.invoke("ensureLogin", args.clone()).await,
        json!({"ok":true})
    );
    assert_eq!(
        evaluate(&ui, "!forwarded.some(e => e.type === 'qr' && e.image)").await,
        true
    );
    assert_eq!(
        rt.invoke("extractQr", args.clone()).await,
        json!({"ok":true})
    );
    check_ui(&ui, "!el('qrImg').hidden && el('qrImg').naturalWidth > 0").await;
    assert_eq!(
        evaluate(&ui, "[el('qrImg').naturalWidth, el('qrImg').naturalHeight]").await,
        expected
    );
    println!("No preview for a bare login button or ensureLogin, explicit crop {expected}");
    rt.invoke("hideDouyin", args).await;
    assert_eq!(marker(app, "acct-1").await, marker_before);
    check_ui(
        &ui,
        "currentLoggedIn && el('qrImg').hidden && !el('qrImg').hasAttribute('src')",
    )
    .await;
    assert_eq!(win.url().unwrap().path(), "/chat");
    for (via, mode) in [("手动", "bridge"), ("预刷新", "retry")] {
        win.eval(format!("window.emptyOnce = '{}'", mode)).unwrap();
        assert_eq!(rt.parse_friends("acct-1", via).await, Ok(1));
        assert_eq!(rt.rows("acct-1")[0]["nickname"], marker_before);
    }
    assert_eq!(
        evaluate(&ui, "!el('logBox').textContent.includes('解析结果为空')").await,
        true
    );
    println!("Empty DOM read recovered by delayed bridge and by a second pre-refresh read");
    logged_out_home(app, &win).await;
    assert_eq!(rt.parse_friends("acct-1", "预刷新").await.unwrap(), 1);
    assert_eq!(win.url().unwrap().path(), "/chat");
    println!("Live showDouyin probe, manual parse and pre-refresh from stale false checked");
}

async fn qr_ui_cases(ui: &WebviewWindow) {
    // Exercise the same selector/visibility check that guards CapturePreview, in the local DOM.
    let script = r#"(() => {
        const region = REGION_FN;
        window.__dshDocument = 'doc';
        window.__dshQrMiss = 'key';
        let login = false;
        window.DouyinAuto = {detectLoginState: () => login};
        const read = () => region('doc', 'key');
        const out = {noCard:read()};
        const card = document.createElement('div');
        card.style.cssText = 'position:fixed;z-index:99999;top:10px;left:20px;width:240px;height:260px;background:white';
        card.setAttribute('role','dialog');
        card.textContent = '帮助';
        document.body.append(card);
        out.unrelated = read();
        card.textContent = '扫码登录';
        out.card = read()?.slice(0,4);
        out.wrongKey = region('doc','previous');
        card.style.opacity = '0';
        out.hidden = read();
        card.style.opacity = '1';
        login = 'pending'; out.pending = read();
        login = true; out.loggedIn = read();
        login = false;
        card.style.width = '100vw'; card.style.height = '100vh'; card.style.left = card.style.top = '0';
        out.full = read();
        card.remove();
        delete window.DouyinAuto;
        delete window.__dshDocument;
        delete window.__dshQrMiss;
        return out;
    })()"#.replace("REGION_FN", douyin_webview::LOGIN_REGION);
    assert_eq!(
        evaluate(ui, &script).await,
        json!({
            "noCard":null, "unrelated":null, "card":[20,10,260,270], "wrongKey":null,
            "hidden":null, "pending":null, "loggedIn":null, "full":null
        })
    );
    let checks = evaluate(
        ui,
        r#"(() => {
        const q = el('qrImg'), ph = el('qrPlaceholder');
        const clear = () => q.hidden && !q.hasAttribute('src') && !ph.hidden;
        const qr = {type:'qr',accountId:curId(),image:document.createElement('canvas').toDataURL()};
        const login = loggedIn => handleEvent({type:'loginState',accountId:curId(),loggedIn});
        login(false); handleEvent(qr);
        const shown = !q.hidden && q.hasAttribute('src') && ph.hidden;
        handleEvent({...qr, image:''});
        const empty = clear();
        handleEvent(qr); login(true);
        const cleared = clear();
        handleEvent(qr);
        const late = clear() && ph.textContent === '当前账号已登录';
        login(false); handleEvent(qr);
        switchAccount('acct-2');
        const switched = clear();
        handleEvent(qr);
        return {shown,empty,cleared,late,switched,during:clear()};
    })()"#,
    )
    .await;
    assert_eq!(
        checks,
        json!({"shown":true,"empty":true,"cleared":true,"late":true,"switched":true,"during":true})
    );
    check_ui(
        ui,
        "curId()==='acct-2' && !switchingAccount && !el('qrImg').hasAttribute('src')",
    )
    .await;
    ui.eval("switchAccount('acct-1')").unwrap();
    check_ui(ui, "curId()==='acct-1' && !switchingAccount").await;
    let rt = runtime(ui.app_handle());
    rt.observed_login("acct-1", true, false);
    check_ui(ui, "currentLoggedIn === true").await;
    ui.eval(r#"
        renderStatus(false);
        handleEvent({type:'qr',accountId:curId(),image:document.createElement('canvas').toDataURL()});
        refreshAccountState().then(() => window.snapshotApplied = true);
    "#).unwrap();
    check_ui(ui, "window.snapshotApplied && currentLoggedIn === true && el('qrImg').hidden && !el('qrImg').hasAttribute('src') && el('qrPlaceholder').textContent==='当前账号已登录'").await;
    #[cfg(feature = "webview-tests")]
    render_fixture(ui, "fixture-logged-in.png").await;
    rt.observed_login("acct-1", false, false);
    check_ui(
        ui,
        "currentLoggedIn === false && !el('qrPlaceholder').textContent.includes('已登录')",
    )
    .await;
    println!("QR card visibility, empty image, tab switch, late QR and login snapshot checked");
}

async fn exercise(app: AppHandle) {
    let ui = app.get_webview_window("main").unwrap();
    until("rendered first frame", || {
        app.state::<Desktop>()
            .events
            .lock()
            .unwrap()
            .logs
            .iter()
            .any(|entry| entry["message"] == "主界面已打开")
    })
    .await;
    assert!(!app
        .state::<Desktop>()
        .events
        .lock()
        .unwrap()
        .logs
        .iter()
        .any(|entry| entry["message"]
            .as_str()
            .unwrap()
            .contains("主界面加载超时")));
    ui.eval("window.dsx.invoke('uiReady').then(r => window.readyReply = r)")
        .unwrap();
    check_ui(&ui, "window.readyReply?.ok === true").await;
    let cases = evaluate(&ui, &douyin_webview::spark_fixture()).await;
    println!("Spark detection: {cases}");
    assert_eq!(cases["failed"], json!([]), "{cases}");
    assert!(cases["passed"].as_u64().unwrap() >= 20);
    assert_eq!(evaluate(&ui, "window.issues").await, json!([]));
    qr_ui_cases(&ui).await;
    drop(ui);
    #[cfg(feature = "webview-tests")]
    exercise_lifecycle(app).await;
    #[cfg(not(feature = "webview-tests"))]
    request_close(&app, true);
}

#[cfg(feature = "webview-tests")]
async fn exercise_lifecycle(app: AppHandle) {
    let desktop = app.state::<Desktop>();
    let rt = runtime(&app);
    let logs = || {
        desktop
            .events
            .lock()
            .unwrap()
            .logs
            .iter()
            .map(|entry| entry["message"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let ui = app.get_webview_window("main").unwrap();
    open_ui(&app).unwrap();
    assert!(!ui.is_visible().unwrap());
    check_ui(
        &ui,
        r#"document.querySelector('.ver')?.textContent==='v1.0.0'
        && document.querySelectorAll('.acctTab').length===2
        && document.querySelector('#logBox').textContent.includes('主界面已打开')
        && document.querySelector('#lowMemoryMode').checked
        && document.querySelector('#smtpPass').placeholder.includes('重填')
        && !document.querySelector('#smtpPassHint').hidden
        && document.querySelector('#smtpPassHint').textContent.includes('留空')
        && getComputedStyle(document.querySelector('.contentRow')).display==='grid'
        && document.querySelector('#autoStartStatus').style.fontSize==='11px'
        && document.querySelector('#autoStartStatus').textContent.includes('未写入')"#,
    )
    .await;
    let before = mem_stats::snapshot().unwrap();
    println!("UI: {}", before.summary());
    assert!(before.webview_count > 0);
    render_fixture(&ui, "fixture-main.png").await;
    ui.eval("el('tabBtnSchedule').click()").unwrap();
    render_fixture(&ui, "fixture-schedule.png").await;
    ui.eval("el('tabBtnSettings').click(); document.querySelector('.smtpPanel').open=true; el('smtpPass').scrollIntoView({block:'center'})").unwrap();
    render_fixture(&ui, "fixture-settings.png").await;
    ui.eval("document.querySelector('.smtpPanel').open=false; el('tabBtnDaily').click()").unwrap();
    log_line(&app, "test-live-event");
    check_ui(
        &ui,
        "el('logBox').textContent.split('test-live-event').length===2",
    )
    .await;
    ui.eval("el('btnCal').click(); el('uiParticles').click(); el('btnSaveCfg').click()")
        .unwrap();
    check_ui(&ui,"!el('calPopup').hidden && !!document.querySelector('.particles') && el('logBox').textContent.includes('配置已保存')").await;
    assert!(rt.cfg().ui_particles);
    assert!(rt.cfg().smtp_pass_undecryptable);
    ui.eval("el('btnCal').click(); switchAccount('acct-2')")
        .unwrap();
    check_ui(&ui, "curId()==='acct-2' && !el('btnSaveCfg').disabled").await;
    ui.eval("switchAccount('acct-1')").unwrap();
    check_ui(&ui, "curId()==='acct-1' && !el('btnSaveCfg').disabled").await;
    println!("Real UI: bridge, styles, settings, calendar, switching accounts, log and E6 checked");
    let a = marker(&app, "acct-1").await;
    let account = json!({"accountId":"acct-1"});
    for method in ["ensureLogin", "extractQr", "hideDouyin"] {
        assert_eq!(rt.invoke(method, account.clone()).await, json!({"ok":true}));
    }
    assert_eq!(
        rt.invoke("detectLogin", account.clone()).await,
        json!({"loggedIn":true})
    );
    ui.eval("window.forwarded=[]; dsx.onEvent(e=>{if (e.type!=='log') forwarded.push(e)});")
        .unwrap();
    let source = app.get_webview_window("douyin-acct-1").unwrap();
    source.eval(r#"
    for (const [name,args] of [
       ['qr',['','sample']],['qrFailed',['fixture']],['enterChat',[false,'N','note']],
       ['backList',[true,'returned']],['progress',[1,2,'N','stage']],['sendResult',[false,'N','detail']]
    ]) window.chrome.webview.postMessage(JSON.stringify({name,args}));
    "#).unwrap();
    check_ui(&ui, "window.forwarded?.some(e=>e.type==='sendResult')").await;
    assert_eq!(evaluate(&ui,"forwarded.filter(e=>['qr','qrFailed','enterChat','backList','progress','sendResult'].includes(e.type))").await,json!([
        {"type":"enterChat","accountId":"acct-1","ok":false,"nickname":"N","message":"note"},
        {"type":"backList","accountId":"acct-1","ok":true,"message":"returned"},
        {"type":"progress","accountId":"acct-1","index":1,"total":2,"nickname":"N","stage":"stage"},
        {"type":"sendResult","accountId":"acct-1","ok":false,"nickname":"N","text":"detail"}
    ]));
    drop(source);
    let b = marker(&app, "acct-2").await;
    assert_ne!(a, b);
    println!(
        "UI + 2 partitions: {}",
        mem_stats::snapshot().unwrap().summary()
    );
    sleep(Duration::from_millis(450)).await;
    assert!(logs()
        .iter()
        .any(|s| s.contains("放行外域子框架 https://captcha.example.invalid")));
    assert_eq!(
        logs().iter().filter(|s| s.contains("FINGERPRINT")).count(),
        2
    );
    assert!(CHROME_HEADERS.load(Ordering::SeqCst) >= 2);
    assert!(logs().iter().any(|l| l.contains("FINGERPRINT:")
        && l.contains("Google Chrome/v")
        && l.contains("Chrome/")
        && !l.contains("Edg/")));
    home_login_cases(&app, &a).await;
    assert!(!logs().iter().any(|s| s.contains("子框架 about:")));
    let account = app.get_webview_window("douyin-acct-2").unwrap();
    account
        .navigate("https://douyin.com.example.invalid/".parse().unwrap())
        .unwrap();
    until("blocked top-level navigation", || {
        logs().iter().any(|s| s.contains("拦截顶层导航"))
    })
    .await;
    assert_eq!(account.url().unwrap().host_str(), Some("www.douyin.com"));
    drop(account);
    app.get_webview_window("douyin-acct-2")
        .unwrap()
        .close()
        .unwrap();
    until("X hides account", || {
        logs().iter().any(|s| s.contains("窗口已隐藏"))
    })
    .await;
    assert!(app.get_webview_window("douyin-acct-2").is_some());
    douyin_webview::destroy_douyin(app.clone(), "acct-1".into())
        .await
        .unwrap();
    until("first window destroyed", || {
        app.get_webview_window("douyin-acct-1").is_none()
    })
    .await;
    assert_eq!(a, marker(&app, "acct-1").await);
    check_ui(&ui, "el('friendBody').textContent.includes('🔥')").await;
    drop(ui);
    let win = app.get_webview_window("douyin-acct-1").unwrap();
    logged_out_home(&app, &win).await;
    let args =
        json!({"accountId":"acct-1","message":"fixture-text-never-log","skipSentToday":true});
    let (first, second) = tokio::join!(
        rt.invoke("sendNow", args.clone()),
        rt.invoke("sendNow", args.clone())
    );
    assert_eq!(first["done"], 1, "{first}");
    assert_eq!(second["done"], 0, "{second}");
    assert_eq!(win.url().unwrap().path(), "/chat");
    drop(win);
    assert!(
        logs()
            .iter()
            .filter(|s| s.contains("切回会话页核验登录"))
            .count()
            >= 3
    );
    let history = rt.invoke("getSendHistory", args.clone()).await;
    assert!(history["history"]
        .as_object()
        .unwrap()
        .values()
        .any(|d| d["ok"] == 1));
    let completed = || {
        logs()
            .iter()
            .filter(|s| s.contains("队列完成，成功 1"))
            .count()
    };
    assert_eq!(completed(), 1);
    tray_action(&app, "send");
    until("tray invokes active account send", || completed() == 2).await;
    assert_eq!(
        rt.invoke("getSendHistory", json!({"accountId":"acct-2"}))
            .await,
        json!({"history":{}})
    );
    let disk_log = fs::read_to_string(rt.paths.data.join("logs/app.log")).unwrap();
    assert!(!disk_log.contains("fixture-text-never-log"));
    println!("Offline send, concurrent skip, calendar and log privacy checked");
    rt.invoke("saveConfig", json!({"config":{"lowMemoryMode":false}}))
        .await;
    rt.reclaim_now("acct-1").await;
    assert!(douyin_webview::is_offline(&app, "acct-1"));
    check_ui(
        &app.get_webview_window("main").unwrap(),
        "el('netStateLabel').textContent.includes('抖音离线')",
    )
    .await;
    until("offline document", || {
        app.get_webview_window("douyin-acct-1")
            .unwrap()
            .url()
            .unwrap()
            .as_str()
            == "about:blank"
    })
    .await;
    assert!(!douyin_webview::is_offline(&app, "acct-2"));
    douyin_webview::connect(&app, "acct-1", false)
        .await
        .unwrap();
    douyin_webview::ready(&app, "acct-1").await.unwrap();
    assert!(!douyin_webview::is_offline(&app, "acct-1"));
    check_ui(
        &app.get_webview_window("main").unwrap(),
        "el('netStateLabel').textContent.includes('抖音在线')",
    )
    .await;
    rt.invoke("saveConfig", json!({"config":{"lowMemoryMode":true}}))
        .await;
    if std::env::var_os("DSH_TEST_REAL_IDLE").is_some() {
        let started = tokio::time::Instant::now();
        sleep(Duration::from_secs(58)).await;
        assert!(douyin_webview::exists(&app, "acct-1"));
        until("60s idle timer", || !douyin_webview::exists(&app, "acct-1")).await;
        println!("Reclaimed after {:.1}s", started.elapsed().as_secs_f64());
    } else {
        rt.reclaim_now("acct-1").await;
    }
    until("idle destruction", || {
        !douyin_webview::exists(&app, "acct-1")
    })
    .await;
    assert_eq!(a, marker(&app, "acct-1").await);
    println!("Offline, reconnect, idle reclaim and partition recovery checked");
    let partition = rt.paths.partition("acct-1").unwrap();
    assert!(partition.is_dir());
    let result = rt.invoke("removeAccount", args).await;
    assert_eq!(result["ok"], true, "{result}");
    assert!(!partition.exists());
    tray_action(&app, "clear");
    until("tray destroys only account windows", || {
        app.webview_windows().len() == 1 && app.get_webview_window("main").is_some()
    })
    .await;
    let ui = app.get_webview_window("main").unwrap();
    // The real delete button reloads the surviving account before the next
    // settings save. Do the same after the direct removeAccount call above.
    ui.eval("reloadConfig().then(() => window.reloaded = true)")
        .unwrap();
    check_ui(
        &ui,
        "window.reloaded && curId()==='acct-2' && friends.length===1",
    )
    .await;
    ui.set_size(tauri::LogicalSize::new(1112., 782.)).unwrap();
    ui.set_position(tauri::LogicalPosition::new(16., 28.))
        .unwrap();
    sleep(Duration::from_millis(350)).await;
    let mut expected = Bounds::default();
    expected.capture(&ui).unwrap();
    assert_eq!((expected.width, expected.height), (1112, 782));
    assert_eq!(evaluate(&ui, "window.issues").await, json!([]));
    assert_eq!(
        evaluate(&ui, "el('disableGpu').click(); el('disableGpu').checked").await,
        true
    );
    ui.close().unwrap();
    drop(ui);
    until("tray only", || {
        app.webview_windows().is_empty() && mem_stats::snapshot().unwrap().children_count == 0
    })
    .await;
    let saved = config::load_config(&rt.paths.data);
    assert_eq!(saved.accounts.len(), 1);
    assert_eq!(saved.active_account_id, "acct-2");
    assert_eq!(Bounds::load(&saved.win_bounds), expected);
    assert!(saved.smtp_pass_undecryptable && saved.disable_gpu);
    println!("Tray only: {}", mem_stats::snapshot().unwrap().summary());
    tray_action(&app, "memory");
    assert!(fs::read_to_string(rt.paths.data.join("logs/app.log"))
        .unwrap()
        .contains("内存 PID"));
    tray_action(&app, "open");
    until("recreate", || app.get_webview_window("main").is_some()).await;
    let ui = app.get_webview_window("main").unwrap();
    check_ui(&ui,"document.querySelector('#logBox')?.textContent.includes('内存 PID') && document.querySelector('.ver')?.textContent==='v1.0.0'").await;
    until("second page finished", || {
        logs().iter().filter(|s| s.contains("主界面已打开")).count() == 2
    })
    .await;
    assert!(!ui.is_visible().unwrap());
    assert!(!logs().iter().any(|s| s.contains("主界面加载超时")));
    let mut restored = Bounds::default();
    restored.capture(&ui).unwrap();
    assert_eq!(restored, expected);
    assert!(mem_stats::snapshot().unwrap().webview_count > 0);
    ui.eval("el('lowMemoryMode').click()").unwrap();
    until("low memory setting", || !rt.cfg().low_memory_mode).await;
    until("regular mode recreates window", || {
        douyin_webview::exists(&app, "acct-2")
    })
    .await;
    ui.eval("el('lowMemoryMode').click()").unwrap();
    until("low memory re-enabled", || rt.cfg().low_memory_mode).await;
    assert_eq!(evaluate(&ui, "window.issues").await, json!([]));
    ui.close().unwrap();
    drop(ui);
    until("X destroys UI, retains account", || {
        app.get_webview_window("main").is_none()
    })
    .await;
    assert!(douyin_webview::exists(&app, "acct-2"));
    assert!(!is_exiting(&app));
    println!("Tray restore, bounds, recent logs, low memory toggle and zero CSP/JS errors checked");
    tray_action(&app, "open");
    until("final restore", || app.get_webview_window("main").is_some()).await;
    until("third frame rendered", || {
        logs().iter().filter(|s| s.contains("主界面已打开")).count() == 3
    })
    .await;
    assert!(!logs().iter().any(|s| s.contains("主界面加载超时")));
    let ui = app.get_webview_window("main").unwrap();
    check_ui(&ui,"document.querySelector('#disableGpu')?.checked && document.querySelector('#closeTray')?.checked").await;
    empty_account_cases(&app, &ui).await;
    assert_eq!(
        evaluate(&ui, "el('closeExit').click(); el('closeExit').checked").await,
        true
    );
    ui.close().unwrap();
}

#[cfg(feature = "webview-tests")]
async fn empty_account_cases(app: &AppHandle, ui: &WebviewWindow) {
    let rt = runtime(app);
    assert!(rt.paths.isolated);
    for method in ["ensureLogin", "extractQr", "showDouyin", "buttons"] {
        let old = rt.cfg().active_account_id;
        let removed = rt.invoke("removeAccount", json!({"accountId":old})).await;
        assert_eq!(removed["ok"], true, "{removed}");
        assert!(rt.cfg().accounts.is_empty());
        if method == "buttons" {
            ui.eval("reloadConfig().then(() => window.blankReady = true)")
                .unwrap();
            check_ui(
                ui,
                "window.blankReady && !curId() && !document.querySelector('.acctTab')",
            )
            .await;
            ui.eval("el('btnEnsureLogin').click();el('btnExtractQr').click();el('btnShowDouyin').click()").unwrap();
            check_ui(ui, "document.querySelector('.acctTab.active .acctName')?.textContent==='账号1' && currentLoggedIn === true").await;
            render_fixture(ui, "fixture-first-account.png").await;
            assert_eq!(
                evaluate(
                    ui,
                    "!/窗口不可用|账号不存在/.test(el('logBox').textContent)"
                )
                .await,
                true
            );
        } else {
            let result = rt.invoke(method, json!({"accountId":""})).await;
            assert_eq!(result, json!({"ok":true}), "{method}");
        }
        let saved = config::load_config(&rt.paths.data);
        assert_eq!(saved.accounts.len(), 1);
        assert_eq!(saved.accounts[0].name, "账号1");
        assert_eq!(saved.active_account_id, saved.accounts[0].id);
        assert!(douyin_webview::exists(app, &saved.active_account_id));
    }
    println!("All three commands and simultaneous UI clicks created one persisted first account");
}

#[cfg(not(feature = "webview-tests"))]
#[test]
fn spark_detection_cached_first_frame_and_qr_login_guards() {
    run_isolated();
}

#[cfg(feature = "webview-tests")]
#[test]
fn offline_lifecycle() {
    run_isolated();
}

fn run_isolated() {
    // Give the WebView2/Win32 event loop a normal stack on the Rust test harness.
    let thread = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let dir = crate::test_support::test_dir();
            let paths = Paths::parse(["--data-dir".into(), dir.path().into()]).unwrap();
            fs::write(paths.data.join("config.json"),json!({
                "accounts":[{"id":"acct-1","targets":["FixtureFriend"," FixtureFriend "],"networkMode":"auto","intervalMs":3100},{"id":"acct-2"}],
                "activeAccountId":"acct-1","smtpPass":"enc:fixture"
            }).to_string()).unwrap();
            douyin_xuhuohua_helper::core::friends::save_cached_friends(
                &paths.data, "acct-1", &[json!({"nickname":"FixtureFriend","hasSpark":true})]
            ).unwrap();
            let app = builder()
                .any_thread()
                .setup(move |app| {
                    let logs = Arc::new(Logs::new(&paths.data));
                    app.manage(Runtime::new(paths, logs, Some(app.handle().clone())));
                    #[cfg(feature = "webview-tests")]
                    tray(app.handle())?;
                    open_ui(app.handle())?;
                    let app = app.handle().clone();
                    tauri::async_runtime::spawn(async move {
                        let result = tokio::spawn(exercise(app.clone())).await;
                        if result.is_ok() {
                            // A real close with closeBehavior=exit must end the event loop by itself.
                            sleep(Duration::from_secs(12)).await;
                            eprintln!("Timed out waiting for exit");
                        }
                        let _ = destroy_all_douyin(app.clone()).await;
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.destroy();
                        }
                        app.state::<Desktop>().exiting.store(true, Ordering::SeqCst);
                        app.exit(1);
                    });
                    Ok(())
                })
                .build(tauri::generate_context!())
                .unwrap();
            let code = app.run_return(keep_tray);
            // WebView2 releases profile locks asynchronously even on a failed assertion.
            for _ in 0..60 {
                if mem_stats::snapshot().unwrap().webview_count == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert_eq!(mem_stats::snapshot().unwrap().webview_count,0);
            #[cfg(feature = "webview-tests")]
            if code == 0 {
                let cfg=config::load_config(dir.path());
                assert_eq!(cfg.close_behavior,"exit");
                assert!(cfg.smtp_pass_undecryptable);
                println!("Direct exit: saved pending changes and released all WebViews");
            }
            dir.close().expect("清理本次隔离目录");
            code
        })
        .unwrap();
    assert_eq!(thread.join().unwrap(), 0);
}
