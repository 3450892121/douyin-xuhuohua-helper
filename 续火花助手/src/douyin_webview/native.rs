use super::{err, injection, Message, Reply, Session, WebviewWindow};
use crate::nav_guard::{
    is_allowed_navigation_url, is_local_frame_document, should_block_frame_navigation,
    trusted_source,
};
use serde_json::json;
use std::collections::HashSet;
use tokio::sync::oneshot;
use webview2_com::{
    take_pwstr, ExecuteScriptCompletedHandler,
    Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, ICoreWebView2Settings2, ICoreWebView2_2, COREWEBVIEW2_PERMISSION_STATE_DENY,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
    },
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, PermissionRequestedEventHandler,
    WebMessageReceivedEventHandler, WebResourceRequestedEventHandler,
};
use windows::core::{w, Interface, Result as ComResult, BOOL, HSTRING, PWSTR};

// Keep all COM pointers on the WebView2 apartment, and propagate actual setup errors to the command.
async fn on_core(
    win: &WebviewWindow,
    action: impl FnOnce(ICoreWebView2) -> ComResult<()> + Send + 'static,
) -> Reply {
    let (tx, rx) = oneshot::channel();
    win.with_webview(move |wv| {
        let result = unsafe { wv.controller().CoreWebView2() }.and_then(action);
        let _ = tx.send(result.map_err(err));
    })
    .map_err(err)?;
    rx.await.map_err(|_| "WebView2 已关闭".to_owned())?
}

fn read(f: impl FnOnce(*mut PWSTR) -> ComResult<()>) -> ComResult<String> {
    let mut p = PWSTR::null();
    f(&mut p)?;
    Ok(take_pwstr(p))
}

const OFFLINE_HTML:&str="<!doctype html><meta charset=utf-8><title>自动断网</title><h2>当前账号已自动断网</h2><p>打开抖音页、刷新好友或下次发送前会自动恢复联网。</p>";

fn offline_document(url: &str) -> bool {
    use base64::{engine::general_purpose::STANDARD, Engine};
    url.strip_prefix("data:text/html;charset=utf-8;base64,")
        .is_some_and(|data| data == STANDARD.encode(OFFLINE_HTML))
}

fn origin(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => u.origin().ascii_serialization(),
        Ok(u) => format!("{}:", u.scheme()),
        Err(_) => "无效地址".into(),
    }
}

pub(super) async fn post(
    win: &WebviewWindow,
    action: &'static str,
    doc: String,
    key: Option<String>,
) -> Reply {
    let body = json!({"action":action,"document":doc,"key":key}).to_string();
    on_core(win, move |core| unsafe {
        let source = read(|out| core.Source(out))?;
        if !trusted_source(&source) || (action == "parse_friends" && !super::on_chat(&source)) {
            return Err(windows::Win32::Foundation::E_ACCESSDENIED.into());
        }
        core.PostWebMessageAsJson(&HSTRING::from(body))
    })
    .await
}

pub(super) async fn install(win: &WebviewWindow, session: Session) -> Reply {
    on_core(win, move |core| unsafe {
        // The COM object owns its handlers. They capture only app state, never the controller/core.
        let mut token = 0;
        let settings = core.Settings()?.cast::<ICoreWebView2Settings2>()?;
        let raw = read(|p| settings.UserAgent(p)).unwrap_or_default();
        settings.SetUserAgent(&HSTRING::from(build_chrome_ua(&raw)))?;
        install_hints(&core, major(&raw))?;
        let s = session.clone();
        core.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                if let Some(a) = args {
                    let url = read(|out| a.Uri(out)).unwrap_or_default();
                    // Only consume the one-shot permit for the exact local document.
                    if offline_document(&url)
                        && s.with(|st| std::mem::take(&mut st.offline_navigation)) == Some(true)
                    {
                        return Ok(());
                    }
                    if !is_allowed_navigation_url(&url)
                        || s.with(|st| st.offline.is_some()) != Some(false)
                    {
                        a.SetCancel(true)?;
                        s.log(&format!("WARN 拦截顶层导航 {}", origin(&url)));
                        return Ok(());
                    }
                    let mut id = 0;
                    a.NavigationId(&mut id)?;
                    s.with(|st| {
                        if st.navigation != Some(id) {
                            st.navigation = Some(id);
                            st.document = None;
                            st.ready = false;
                            st.login_state
                                .navigate(super::on_chat(&url), tokio::time::Instant::now());
                            st.login_check = false;
                            st.parsing = None;
                            st.has_qr = false;

                            st.pending = None;
                        }
                    });
                }
                Ok(())
            })),
            &mut token,
        )?;

        let s = session.clone();
        let mut seen = HashSet::new();
        core.add_FrameNavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                if let Some(a) = args {
                    let url = read(|out| a.Uri(out)).unwrap_or_default();
                    if is_local_frame_document(&url) {
                        return Ok(());
                    }
                    let blocked = should_block_frame_navigation(&url);
                    if blocked {
                        a.SetCancel(true)?;
                    }
                    if (blocked || !is_allowed_navigation_url(&url))
                        && seen.len() < 200
                        && seen.insert(origin(&url))
                    {
                        let what = if blocked {
                            "WARN 拦截子框架"
                        } else {
                            "放行外域子框架"
                        };
                        s.log(&format!("{what} {}", origin(&url)));
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;

        let s = session.clone();
        core.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(a) = args {
                    a.SetHandled(true)?;
                    s.log(&format!(
                        "WARN 拒绝弹窗 {}",
                        origin(&read(|out| a.Uri(out)).unwrap_or_default())
                    ));
                }
                Ok(())
            })),
            &mut token,
        )?;

        let s = session.clone();
        core.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(a) = args {
                    a.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                    s.log("WARN 已拒绝网页权限请求");
                }
                Ok(())
            })),
            &mut token,
        )?;

        let s = session.clone();
        let mut rejected = false;
        core.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
                if let (Some(core), Some(a)) = (sender, args) {
                    let source = read(|out| a.Source(out))?;
                    if !trusted_source(&source) || !trusted_source(&read(|out| core.Source(out))?) {
                        return Ok(());
                    }
                    let Ok(raw) = read(|out| a.TryGetWebMessageAsString(out)) else {
                        return Ok(());
                    };
                    if let Some(msg) = Message::parse(&source, &raw) {
                        s.dispatch(msg);
                    } else if !rejected {
                        rejected = true;
                        s.log("WARN 已拒绝无效或超长的桥接消息");
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;

        let s = session;
        core.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                let (Some(core), Some(a)) = (sender, args) else {
                    return Ok(());
                };
                let mut id = 0;
                let mut success = BOOL::default();
                a.NavigationId(&mut id)?;
                a.IsSuccess(&mut success)?;
                let url = read(|out| core.Source(out))?;
                if !trusted_source(&url) {
                    return Ok(());
                }
                if !success.as_bool() {
                    s.log("WARN 页面导航失败，请检查网络");
                    return Ok(());
                }
                let doc = format!("{}-{id}", s.generation);
                let first = s.with(|st| {
                    if st.navigation != Some(id) || st.document.is_some() {
                        return false;
                    }
                    st.login_state.on_chat = super::on_chat(&url);
                    st.document = Some(doc.clone());
                    true
                });
                if first != Some(true) {
                    return Ok(());
                }
                let callback = s.clone();
                let script = HSTRING::from(injection(&doc));
                let done = ExecuteScriptCompletedHandler::create(Box::new(move |hr, value| {
                    let ready = hr.is_ok() && value == "true";
                    if callback.with(|st| {
                        if st.document.as_ref() != Some(&doc) {
                            return false;
                        }
                        st.ready = ready;
                        true
                    }) == Some(true)
                    {
                        callback.log(if ready {
                            "注入完成，桥接就绪"
                        } else {
                            "WARN 脚本初始化失败"
                        });
                    }
                    Ok(())
                }));
                if let Err(e) = core.ExecuteScript(&script, &done) {
                    s.log(&format!("WARN 无法注入 {e}"));
                }
                Ok(())
            })),
            &mut token,
        )?;
        #[cfg(all(test, feature = "webview-tests"))]
        crate::webview_tests::offline_page(&core)?;
        Ok(())
    })
    .await
}

fn major(raw: &str) -> u32 {
    raw.split_whitespace()
        .find_map(|s| {
            s.strip_prefix("Chrome/")?
                .split('.')
                .next()?
                .parse::<u32>()
                .ok()
        })
        .filter(|n| *n > 0)
        .unwrap_or(159)
}
pub fn build_chrome_ua(raw_ua: &str) -> String {
    format!("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36",major(raw_ua))
}
fn install_hints(core: &ICoreWebView2, major: u32) -> ComResult<()> {
    let hints = [
        (
            "Sec-CH-UA",
            format!(r#""Not?A_Brand";v="24", "Chromium";v="{major}", "Google Chrome";v="{major}""#),
        ),
        ("Sec-CH-UA-Mobile", "?0".into()),
        ("Sec-CH-UA-Platform", "\"Windows\"".into()),
        (
            "Sec-CH-UA-Full-Version-List",
            format!(
                r#""Not?A_Brand";v="24.0.0.0", "Chromium";v="{major}.0.0.0", "Google Chrome";v="{major}.0.0.0""#
            ),
        ),
    ];
    unsafe {
        core.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
        let mut token = 0;
        core.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let req = args.Request()?;
                let uri = read(|p| req.Uri(p))?;
                let https = uri.starts_with("https://");
                if !https && !uri.starts_with("http://") {
                    return Ok(());
                }
                let headers = req.Headers()?;
                for (name, value) in &hints {
                    let key = HSTRING::from(*name);
                    let mut exists = BOOL::default();
                    headers.Contains(&key, &mut exists)?;
                    if exists.as_bool() || (https && *name != "Sec-CH-UA-Full-Version-List") {
                        headers.SetHeader(&key, &HSTRING::from(value.as_str()))?;
                    }
                }
                Ok(())
            })),
            &mut token,
        )
    }
}
pub(super) async fn navigate(win: &WebviewWindow, url: &'static str) -> Reply {
    on_core(win, move |core| unsafe {
        core.Navigate(&HSTRING::from(url))
    })
    .await
}

pub(super) async fn offline(win: &WebviewWindow, s: Session, enabled: bool) -> Reply {
    on_core(win, move |core| unsafe {
        if enabled {
            if s.with(|st| st.offline.is_some()) != Some(false) {
                return Ok(());
            }
            let env = core.cast::<ICoreWebView2_2>()?.Environment()?;
            let mut token = 0;
            // The wildcard filter also serves the UA handler. Only detach the offline callback.
            core.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                    if let Some(a) = args {
                        let response = env.CreateWebResourceResponse(
                            None,
                            503,
                            w!("Offline"),
                            w!("Cache-Control: no-store"),
                        )?;
                        a.SetResponse(&response)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            s.with(|st| {
                st.offline = Some(token);
                st.offline_navigation = true;
                st.ready = false;
                st.document = None;
                st.last_nav = None;
            });
            if let Err(e) = core.NavigateToString(&HSTRING::from(OFFLINE_HTML)) {
                core.remove_WebResourceRequested(token)?;
                s.with(|st| {
                    st.offline = None;
                    st.offline_navigation = false;
                });
                return Err(e);
            }
        } else if let Some(Some(token)) = s.with(|st| st.offline) {
            core.remove_WebResourceRequested(token)?;
            s.with(|st| {
                st.offline = None;
                st.offline_navigation = false;
            });
        } else {
            return Ok(());
        }
        crate::runtime::runtime(&s.app).emit(&s.id, json!({"type":"netState","offline":enabled}));
        Ok(())
    })
    .await
}

pub(crate) const LOGIN_REGION: &str = include_str!("login_region.js");
type Region = [f64; 6];

async fn login_region(win: &WebviewWindow, doc: &str, key: &str) -> Reply<Region> {
    let (tx, rx) = oneshot::channel();
    let tx = std::sync::Mutex::new(Some(tx));
    let script = format!("{LOGIN_REGION}({}, {})", json!(doc), json!(key));
    win.eval_with_callback(script, move |raw| {
        if let Some(tx) = tx.lock().unwrap().take() {
            let _ = tx.send(serde_json::from_str::<Region>(&raw).ok());
        }
    })
    .map_err(err)?;
    tokio::time::timeout(std::time::Duration::from_secs(2), rx)
        .await
        .map_err(err)?
        .map_err(err)?
        .ok_or_else(|| "未发现可见的登录区域".into())
}

// Convert CSS coordinates to the captured bitmap's actual size (DPI and zoom may differ).
fn crop_login(bytes: &[u8], [l, t, r, b, w, h]: Region) -> Reply<Vec<u8>> {
    use image::ImageFormat::Png;
    if !(l >= 0.
        && t >= 0.
        && r <= w
        && b <= h
        && r - l >= 96.
        && b - t >= 96.
        && (r - l) * (b - t) <= w * h * 0.8)
    {
        return Err("登录区域无效".into());
    }
    let bitmap = image::load_from_memory_with_format(bytes, Png).map_err(err)?;
    let sx = bitmap.width() as f64 / w;
    let sy = bitmap.height() as f64 / h;
    let (x, y) = ((l * sx).floor() as u32, (t * sy).floor() as u32);
    let right = ((r * sx).ceil() as u32).min(bitmap.width());
    let bottom = ((b * sy).ceil() as u32).min(bitmap.height());
    let cropped = bitmap.crop_imm(x, y, right - x, bottom - y);
    let mut out = std::io::Cursor::new(Vec::new());
    cropped.write_to(&mut out, Png).map_err(err)?;
    Ok(out.into_inner())
}

// Never send a full-page preview to the UI or persist it. Reject a moving/disappearing card.
pub(super) async fn login_preview(win: &WebviewWindow, doc: &str, key: &str) -> Reply<String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let region = login_region(win, doc, key).await?;
    let bytes = capture_png(win).await?;
    if login_region(win, doc, key).await? != region {
        return Err("登录区域已变化".into());
    }
    let crop = crop_login(&bytes, region)?;
    Ok(format!("data:image/png;base64,{}", STANDARD.encode(crop)))
}

async fn capture_png(win: &WebviewWindow) -> Reply<Vec<u8>> {
    use webview2_com::{
        CapturePreviewCompletedHandler,
        Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
    };
    use windows::Win32::{
        Foundation::E_FAIL,
        System::Com::{STREAM_SEEK_END, STREAM_SEEK_SET},
        UI::Shell::SHCreateMemStream,
    };
    let (tx, rx) = oneshot::channel();
    on_core(win, move |core| unsafe {
        let source = read(|p| core.Source(p))?;
        if !trusted_source(&source) || super::on_chat(&source) {
            return Err(E_FAIL.into());
        }
        let stream = SHCreateMemStream(None).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let copy = stream.clone();
        let done = CapturePreviewCompletedHandler::create(Box::new(move |status| {
            status?;
            let mut size = 0;
            copy.Seek(0, STREAM_SEEK_END, Some(&mut size))?;
            if !(100..=16 * 1024 * 1024).contains(&size) {
                return Err(E_FAIL.into());
            }
            copy.Seek(0, STREAM_SEEK_SET, None)?;
            let mut buf = vec![0u8; size as usize];
            let mut count = 0;
            copy.Read(buf.as_mut_ptr().cast(), size as u32, Some(&mut count))
                .ok()?;
            if count as u64 == size {
                let _ = tx.send(buf);
            }
            Ok(())
        }));
        core.CapturePreview(
            COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
            &stream,
            &done,
        )
    })
    .await?;
    tokio::time::timeout(std::time::Duration::from_secs(3), rx)
        .await
        .map_err(err)?
        .map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn login_crop_rejects_whole_page_and_scales_to_capture_pixels() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(800, 600)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let bytes = png.into_inner();
        for rect in [
            [0., 0., 400., 300., 400., 300.],
            [0., 0., 0., 0., 400., 300.],
            [-1., 10., 150., 120., 400., 300.],
        ] {
            assert!(crop_login(&bytes, rect).is_err());
        }
        let crop = crop_login(&bytes, [20., 30., 140., 130., 400., 300.]).unwrap();
        let image = image::load_from_memory_with_format(&crop, image::ImageFormat::Png).unwrap();
        assert_eq!((image.width(), image.height()), (240, 200));
    }
    #[test]
    fn exact_local_document_only() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let page = format!(
            "data:text/html;charset=utf-8;base64,{}",
            STANDARD.encode(OFFLINE_HTML)
        );
        assert!(offline_document(&page));
        assert!(!offline_document(&(page + "A")));
        assert!(!offline_document("about:blank"));
        assert!(!offline_document("data:text/html,<script>bad()</script>"));
    }
    #[test]
    fn edge_to_chrome() {
        let ua = build_chrome_ua("Mozilla/5.0 Chrome/151.33.5.7 Electron/44.1 Edg/151.0");
        assert_eq!(ua,"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/151.0.0.0 Safari/537.36");
        assert!(!ua.contains("Edg/") && !ua.contains("Electron/"));
        assert!(build_chrome_ua("Chrome/bad").contains("Chrome/159.0.0.0"));
    }
}
