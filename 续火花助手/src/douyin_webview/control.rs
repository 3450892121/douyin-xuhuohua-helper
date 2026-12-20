use super::*;

impl Session {
    // A history.pushState transition can change the path without loading a new document.
    fn on_chat_page(&self, win: &WebviewWindow) -> Reply<bool> {
        let chat = on_chat(win.url().map_err(err)?.as_str());
        self.with(|st| {
            if st.ready && chat != st.login_state.on_chat {
                st.login_state.navigate(chat, Instant::now());
            }
            st.ready && chat
        })
        .ok_or_else(|| "窗口已销毁".into())
    }

    pub(super) async fn nav_to(&self, win: &WebviewWindow, url: &'static str, why: &str) -> Reply {
        let load = self
            .with(|st| {
                // A completed navigation followed by a move away from /chat is
                // not an in-flight duplicate, even within the debounce window.
                let left_chat = url == chat_url() && st.ready && !st.login_state.on_chat;
                if !left_chat
                    && st
                        .last_nav
                        .is_some_and(|(u, t)| u == url && t.elapsed() < Duration::from_secs(3))
                {
                    return false;
                }
                st.last_nav = Some((url, Instant::now()));
                st.ready = false;
                true
            })
            .ok_or("窗口已销毁")?;
        if load {
            self.log(&format!("{why}，加载 {url}"));
            if let Err(e) = native::navigate(win, url).await {
                self.with(|st| st.last_nav = None);
                return Err(e);
            }
        }
        Ok(())
    }
    pub(super) fn observe(&self, ok: bool) {
        let Some((action, chat)) = self.with(|st| {
            let action = st.login_state.update(ok, Instant::now());
            if action != LoginAction::Wait {
                st.login = Some(ok);
                if ok {
                    st.has_qr = false;
                }
            }
            (action, st.login_state.on_chat)
        }) else {
            return;
        };
        let s = self.clone();
        if action == LoginAction::Wait {
            // Upstream emits only changes. Recheck the outstanding false without another edge.
            let Some(Some(doc)) = self.with(|st| {
                if st.login_check {
                    return None;
                }
                st.login_check = true;
                st.document.clone()
            }) else {
                return;
            };
            tauri::async_runtime::spawn(async move {
                sleep(Duration::from_secs(3)).await;
                let v = probe(&s.app, &s.id).await;
                if s.with(|st| {
                    if st.document.as_ref() != Some(&doc) || !st.login_check {
                        return false;
                    }
                    st.login_check = false;
                    if v.is_none() {
                        st.login_state.false_since = None;
                    }
                    true
                }) == Some(true)
                {
                    if let Some(ok) = v {
                        s.observe(ok)
                    }
                }
            });
            return;
        }
        self.with(|st| st.login_check = false);
        runtime(&self.app).observed_login(&self.id, ok, chat);

        if matches!(action, LoginAction::Home | LoginAction::Chat) {
            tauri::async_runtime::spawn(async move {
                if let Ok((_, w)) = current(&s.app, &s.id) {
                    let url = if ok { chat_url() } else { home_url() };
                    if let Err(e) = s.nav_to(&w, url, "登录状态变化").await {
                        s.log(&e)
                    }
                }
            });
        }
    }
}

pub fn exists(app: &AppHandle, id: &str) -> bool {
    current(app, id).is_ok()
}
pub fn is_offline(app: &AppHandle, id: &str) -> bool {
    current(app, id)
        .ok()
        .and_then(|(s, _)| s.with(|st| st.offline.is_some()))
        .unwrap_or(false)
}
pub async fn idle(app: &AppHandle, id: &str, low_memory: bool, generation: u64) -> Reply {
    let accounts = app.state::<Accounts>();
    let _lock = accounts.lifecycle.lock().await;
    let Ok((s, win)) = current(app, id) else {
        return Ok(());
    };
    if !runtime(app).can_reclaim(id, generation)
        || s.with(|st| st.pending.is_some() || st.parsing.is_some() || st.visible) != Some(false)
        || win.is_visible().map_err(err)?
    {
        return Ok(());
    }
    if low_memory {
        destroy(app, id).await?
    } else {
        native::offline(&win, s.clone(), true).await?
    }
    Ok(())
}
pub async fn connect(app: &AppHandle, id: &str, show: bool) -> Reply {
    let (s, win) = ensure(app, id, show).await?;
    if s.with(|st| st.ready && (show || st.login == Some(true))) != Some(true)
        || s.on_chat_page(&win)?
    {
        return Ok(());
    }
    if !show || probe(app, id).await == Some(true) {
        s.nav_to(&win, chat_url(), "返回会话页").await?;
    }
    Ok(())
}

// Reading and sending require a conversation check even when the home page
// reported false or never emitted a login state. Do not force this for QR login.
pub async fn chat_ready(app: &AppHandle, id: &str) -> Reply<Uuid> {
    let (s, win) = current(app, id)?;
    ready(app, id).await?;
    if !s.on_chat_page(&win)? {
        s.nav_to(&win, chat_url(), "切回会话页核验登录").await?;
        ready(app, id).await?;
        if !s.on_chat_page(&win)? {
            return Err("未登录".into());
        }
    }
    Ok(s.generation)
}

pub async fn ready(app: &AppHandle, id: &str) -> Reply<Uuid> {
    let (s, _) = current(app, id)?;
    timeout(Duration::from_secs(15), async {
        loop {
            if s.with(|st| st.ready).ok_or("抖音窗口不可用")? {
                return Ok(s.generation);
            }
            sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .map_err(|_| "页面注入超时".to_string())?
}
pub fn same_session(app: &AppHandle, id: &str, generation: Uuid) -> bool {
    current(app, id).is_ok_and(|(s, _)| {
        s.generation == generation
            && s.with(|st| st.ready && st.login_state.on_chat && st.login != Some(false))
                == Some(true)
    })
}
pub async fn probe(app: &AppHandle, id: &str) -> Option<bool> {
    let (s, win) = current(app, id).ok()?;
    let doc = s.with(|st| st.document.clone().filter(|_| st.ready))??;
    let (tx, rx) = oneshot::channel();
    let tx = Mutex::new(Some(tx));
    win.eval_with_callback(format!("window.__dshDocument === {} && window.DouyinAuto ? window.DouyinAuto.detectLoginState() : null",json!(doc)),move|v|{
        let Some(tx)=tx.lock().unwrap().take() else{return};
        let _=tx.send(match v.as_str(){"true"=>Some(true),"false"=>Some(false),_=>None});
    }).ok()?;
    let result = timeout(Duration::from_secs(2), rx).await.ok()?.ok()?;
    if s.with(|st| st.document.as_ref() == Some(&doc)) != Some(true) {
        return None;
    }
    result
}
pub fn confirm_login(app: &AppHandle, id: &str, ok: bool) -> bool {
    let Ok((s, _)) = current(app, id) else {
        return false;
    };
    s.observe(ok);
    s.with(|st| st.login_state.on_chat && st.ready) == Some(true)
}
pub async fn login_action(app: &AppHandle, id: &str, qr: bool) -> Reply {
    connect(app, id, false).await?;
    ready(app, id).await?;
    let (s, win) = current(app, id)?;
    if probe(app, id).await == Some(true) {
        s.observe(true);
        return Ok(());
    }
    if s.with(|st| st.login_state.on_chat) == Some(true) {
        s.nav_to(&win, home_url(), "打开登录页").await?;
        ready(app, id).await?;
    }
    let doc = s
        .with(|st| {
            if qr {
                st.has_qr = false
            }
            st.document.clone()
        })
        .flatten()
        .ok_or("抖音页面未就绪")?;
    let request = qr.then(|| Uuid::new_v4().to_string());
    native::post(
        &win,
        if qr { "extract_qr" } else { "ensure_login" },
        doc.clone(),
        request.clone(),
    )
    .await?;
    sleep(Duration::from_millis(if qr { 1200 } else { 400 })).await;
    let Some(key) = request else { return Ok(()) };
    let can_preview = || s.with(|st| st.can_preview(&doc)) == Some(true);
    if !can_preview() {
        return Ok(());
    }
    match probe(app, id).await {
        Some(true) => {
            s.observe(true);
            return Ok(());
        }
        Some(false) if can_preview() => {}
        _ => return Ok(()),
    }
    let Ok(image) = native::login_preview(&win, &doc, &key).await else {
        return Ok(());
    };
    // A real QR, a login event or navigation may have won the race with capture.
    let accepted = s.with(|st| {
        if !st.can_preview(&doc) {
            return false;
        }
        st.has_qr = true;
        true
    });
    if accepted == Some(true) {
        runtime(app).emit(id, json!({"type":"qr","image":image,"text":""}));
    }
    Ok(())
}

// None is a completed, empty DOM read. Window, transport and persistence errors remain errors.
pub async fn read_list(app: &AppHandle, id: &str) -> Reply<Option<usize>> {
    let (s, win) = current(app, id)?;
    let (tx, rx) = oneshot::channel();
    let key = Uuid::new_v4().to_string();
    let doc = s
        .with(|st| {
            let doc = st
                .document
                .clone()
                .filter(|_| st.ready && st.login_state.on_chat)?;
            if st.parsing.as_ref().is_some_and(|p| !p.tx.is_closed()) {
                return None;
            }
            st.parsing = Some(ReadRequest {
                key: key.clone(),
                tx,
            });
            Some(doc)
        })
        .flatten()
        .ok_or("页面未就绪或正在读取中")?;
    if let Err(e) = native::post(&win, "parse_friends", doc, Some(key)).await {
        s.with(|st| st.parsing = None);
        return Err(e);
    }
    match timeout(Duration::from_secs(180), rx).await {
        Ok(v) => v.map_err(|_| "好友解析已取消".to_owned())?,
        Err(_) => {
            s.with(|st| st.parsing = None);
            Err("好友解析超时".into())
        }
    }
}
