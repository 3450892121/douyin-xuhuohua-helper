use super::*;
use douyin_xuhuohua_helper::core::{notify, schedule};
use std::{env, fs, time::Duration};
use tokio::time::sleep;
use uuid::Uuid;

#[tauri::command]
pub async fn ui_invoke(app: AppHandle, method: String, args: Value) -> Value {
    runtime(&app).invoke(&method, args).await
}

fn version() -> Value {
    json!(env!("CARGO_PKG_VERSION"))
}

fn exe() -> Reply<String> {
    Ok(env::current_exe()
        .map_err(err)?
        .to_string_lossy()
        .into_owned())
}
fn merge(cfg: &Config, fields: &Value) -> Reply<Config> {
    let mut value = json!(cfg);
    let map = fields.as_object().ok_or("配置格式无效")?;
    value.as_object_mut().unwrap().extend(map.clone());
    let mut next = config::migrate_config(&value);
    if next.smtp_pass.is_empty() && cfg.smtp_pass_undecryptable {
        next.smtp_pass_undecryptable = true;
        next.smtp_pass_enc = cfg.smtp_pass_enc.clone();
    }
    Ok(next)
}
impl Runtime {
    // Window state shares the configuration writer, including the in-memory E6 fields.
    pub async fn save_win_bounds(&self, bounds: Value) -> Reply {
        let _edit = self.edits.lock().await;
        let mut cfg = self.cfg();
        cfg.win_bounds = bounds;
        self.persist(cfg)
    }

    fn persist(&self, cfg: Config) -> Reply {
        let mut seen = std::collections::HashSet::new();
        for acct in &cfg.accounts {
            web::label(&acct.id)?;
            if !seen.insert(&acct.id) {
                return Err("账号标识重复".into());
            }
        }
        config::save_config(&self.paths.data, &cfg).map_err(err)?;
        *self.config.lock().unwrap() = cfg;
        Ok(())
    }
    // The caller holds edits until both the active ID and the account have been saved.
    fn add_account(&self, cfg: &mut Config) -> Reply<Account> {
        let acct = Account {
            id: format!("acct-{}", Uuid::new_v4().simple()),
            name: format!("账号{}", cfg.accounts.len() + 1),
            ..Default::default()
        };
        cfg.active_account_id = acct.id.clone();
        cfg.accounts.push(acct.clone());
        self.persist(cfg.clone())?;
        self.schedule_account(&acct.id, &acct);
        Ok(acct)
    }
    pub async fn invoke(&self, method: &str, args: Value) -> Value {
        self.dispatch(method, args)
            .await
            .unwrap_or_else(|e| json!({"ok":false,"error":e}))
    }
    async fn dispatch(&self, method: &str, a: Value) -> Reply<Value> {
        if method == "uiReady" {
            crate::ui_ready(self.app()?);
            return Ok(json!({"ok":true}));
        }
        let _edit = if matches!(
            method,
            "saveConfig"
                | "saveTargets"
                | "addAccount"
                | "removeAccount"
                | "renameAccount"
                | "setActiveAccount"
                | "logout"
        ) {
            Some(self.edits.lock().await)
        } else {
            None
        };
        let mut cfg = self.cfg();
        let first_login =
            matches!(method, "ensureLogin" | "extractQr" | "showDouyin") && cfg.accounts.is_empty();
        if first_login {
            // Recheck under the writer lock. The requested action itself opens the window.
            let _create = self.edits.lock().await;
            cfg = self.cfg();
            if cfg.accounts.is_empty() {
                self.add_account(&mut cfg)?;
            }
        }
        let id = a["accountId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !first_login && !s.is_empty())
            .unwrap_or(&cfg.active_account_id)
            .to_owned();
        let id = id.as_str();
        let success = json!({"ok":true});
        match method {
            "getRecentLogs" => return Ok(crate::recent_logs(self.app()?)),
            "getConfig" => {
                let mut value = json!(cfg);
                value["appVersion"] = version();
                value["smtpPassUndecryptable"] = json!(cfg.smtp_pass_undecryptable);
                return Ok(value);
            }
            "getAutoStart" => {
                let path = exe()?;
                let mut value =
                    schedule::get_auto_start_setting(&*self.registry.lock().unwrap(), &path)
                        .map(|v| json!(v))
                        .unwrap_or_else(
                            |_| json!({"openAtLogin":false,"execPath":"","appPath":path}),
                        );
                value["configEnabled"] = json!(cfg.auto_start);
                return Ok(value);
            }
            "saveConfig" => {
                let mut next = merge(&cfg, &a["config"])?;
                // A UI snapshot may predate the last close. Only the native window owns this field.
                next.win_bounds = cfg.win_bounds.clone();
                // Account deletions have to go through removeAccount to cancel sends and clear partitions.
                if cfg
                    .accounts
                    .iter()
                    .any(|old| !next.accounts.iter().any(|n| n.id == old.id))
                {
                    return Err("账号列表已变化，请刷新配置".into());
                }
                self.persist(next.clone())?;
                self.reschedule_all();
                let applied = schedule::apply_auto_start(
                    &mut *self.registry.lock().unwrap(),
                    &exe()?,
                    next.auto_start,
                );
                if let Some(app) = &self.app {
                    for acct in &next.accounts {
                        let key = &acct.id;
                        if (acct.network_mode != "auto" || next.low_memory_mode)
                            && web::is_offline(app, key)
                        {
                            web::connect(app, key, false).await?;
                        }
                        if web::exists(app, key) {
                            self.schedule_idle_reclaim(key)
                        } else if cfg.low_memory_mode && !next.low_memory_mode {
                            self.start_account(key)
                        }
                    }
                }
                if applied.is_err() {
                    self.log("warn", "配置已保存，但同步系统启动项失败");
                }
                self.log("info", "配置已保存");
                return Ok(success);
            }
            "addAccount" => {
                let acct = self.add_account(&mut cfg)?;
                self.start_account(&acct.id);
                return Ok(json!({"ok":true,"account":acct}));
            }
            "generateTask" => {
                let time = a["time"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        cfg.accounts
                            .iter()
                            .find(|v| v.id == id)
                            .map(|v| v.time.as_str())
                    })
                    .unwrap_or("09:00");
                let task = schedule::generate_schtasks_bat(&exe()?, time, &self.paths.data)
                    .map_err(err)?;
                return Ok(
                    json!({"ok":true,"file":task.path,"create":task.create,"delete":task.delete}),
                );
            }
            "sendTestEmail" => return self.test_email(&merge(&cfg, &a)?).await,
            "memoryStats" => return crate::mem_stats::snapshot().map(|v| json!(v)).map_err(err),
            "getSendHistory" => {
                return Ok(json!({"history":self.history.lock().unwrap().get_send_history(id)}))
            }
            "clearSendHistory" => {
                self.history
                    .lock()
                    .unwrap()
                    .clear_send_history(id)
                    .map_err(err)?;
                return Ok(success);
            }
            _ => (),
        }
        let idx = cfg
            .accounts
            .iter()
            .position(|x| x.id == id)
            .ok_or("账号不存在")?;
        web::label(id)?;
        let live = self.live(id);
        if live.cancelled() {
            return Err("账号正在清理".into());
        }
        match method {
            "saveTargets" => {
                let targets = a["targets"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let clean = friends::dedupe_targets(targets);
                if clean.len() != targets.len() {
                    self.log("warn", "保存目标时已去除重复或无效昵称")
                }
                cfg.accounts[idx].targets = clean;
                self.persist(cfg)?;
                self.schedule_account(id, &self.account(id)?);
            }
            "renameAccount" => {
                if let Some(s) = a["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    cfg.accounts[idx].name = s.into()
                }
                self.persist(cfg)?;
            }
            "setActiveAccount" => {
                if a["accountId"].as_str() != Some(id) {
                    return Err("账号不存在".into());
                }
                cfg.active_account_id = id.into();
                self.persist(cfg)?;
            }
            "removeAccount" | "logout" => self.clear_account(id, method == "removeAccount").await?,
            "showDouyin" => web::connect(self.app()?, id, true).await?,
            "hideDouyin" => {
                if let Ok(app) = self.app() {
                    if web::exists(app, id) {
                        web::hide_douyin(app.clone(), id.into()).await?
                    }
                }
            }
            "ensureLogin" | "extractQr" => {
                let result = web::login_action(self.app()?, id, method == "extractQr").await;
                self.schedule_idle_reclaim(id);
                result?
            }
            "detectLogin" | "getAccountState" => {
                let mut offline = false;
                if let Ok(app) = self.app() {
                    offline = web::is_offline(app, id);
                    if !offline && (method == "detectLogin" || self.login(id).is_none()) {
                        if let Some(v) = web::probe(app, id).await {
                            if v || method == "detectLogin" {
                                web::confirm_login(app, id, v);
                            }
                        }
                    }
                }
                let logged = self.login(id);
                if method == "detectLogin" {
                    return Ok(json!({"loggedIn":logged.unwrap_or(false)}));
                }
                let rows = self.rows(id);
                if logged == Some(true) && rows.is_empty() && !offline {
                    self.auto_parse(id)
                }
                return Ok(
                    json!({"friends":self.sent.lock().unwrap().with_sent_today(id,&rows),"loggedIn":logged,"offline":offline}),
                );
            }
            "parseFriends" => {
                return match self.parse_friends(id, "手动").await {
                    Ok(n) => Ok(json!({"ok":true,"count":n})),
                    Err(e) if e == engine::PARSE_BUSY => {
                        Ok(json!({"ok":false,"busy":true,"error":e}))
                    }
                    Err(e) => Err(e),
                }
            }
            "sendNow" => return Ok(self.run_send(id, a, "手动发送").await),
            _ => return Err(format!("unknown method: {method}")),
        }
        Ok(success)
    }
    pub fn start_account(&self, id: &str) {
        let Some(app) = self.app.clone() else { return };
        let key = id.to_owned();
        let rt = self.clone();
        let live = rt.live(id);
        tauri::async_runtime::spawn(async move {
            let _op = live.operations.read().await;
            if live.cancelled() {
                return;
            }
            match web::connect(&app, &key, false).await {
                Ok(()) => rt.schedule_idle_reclaim(&key),
                Err(e) => rt.log("warn", &format!("启动账号失败 {e}")),
            }
        });
    }
    async fn clear_account(&self, id: &str, remove: bool) -> Reply {
        let path = self.paths.partition(id)?;
        let live = self.live(id);
        live.stop();
        let _ops = live.operations.write().await;
        let result = async {
            if let Some(app) = &self.app {
                web::destroy_douyin(app.clone(), id.into()).await?
            }
            for n in 0..=12 {
                match fs::remove_dir_all(&path) {
                    Ok(()) => break,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    Err(_) if n < 12 => sleep(Duration::from_millis(200)).await,
                    Err(e) => return Err(format!("清除登录态失败：{e}")),
                }
            }
            friends::clear_cached_friends(&self.paths.data, id).map_err(err)?;
            if remove {
                self.sent
                    .lock()
                    .unwrap()
                    .remove_send_log_account(id)
                    .map_err(err)?;
                let mut cfg = self.cfg();
                cfg.accounts.retain(|a| a.id != id);
                cfg.active_account_id = cfg
                    .accounts
                    .first()
                    .map(|a| a.id.clone())
                    .unwrap_or_default();
                self.persist(cfg)?;
            }
            Ok(())
        }
        .await;
        self.live.lock().unwrap().remove(id);
        if let Ok(a) = self.account(id) {
            self.live(id).state.lock().unwrap().last_login = Some(false);
            self.schedule_account(id, &a);
        }
        if result.is_ok() && !remove {
            self.emit(id, json!({"type":"loginState","loggedIn":false}));
        }
        result
    }
    async fn test_email(&self, cfg: &Config) -> Reply<Value> {
        let mut missing = vec![];
        if cfg.smtp_host.trim().is_empty() {
            missing.push("SMTP服务器(smtpHost)")
        }
        if cfg.smtp_user.trim().is_empty() {
            missing.push("发件账号(smtpUser)")
        }
        if cfg.smtp_pass.is_empty() {
            missing.push("SMTP授权码(smtpPass)")
        }
        if cfg.smtp_to.trim().is_empty() {
            missing.push("收件邮箱(smtpTo)")
        }
        if !missing.is_empty() {
            return Err(format!(
                "SMTP 未配置：缺少 {}，请先在设置里填写再试。",
                missing.join("、")
            ));
        }
        let body = format!(
            "这是一封来自抖音续火花助手的测试邮件，说明邮箱提醒配置正确可用。\n发送时间：{}",
            chrono::Local::now()
        );
        notify::send_email(cfg, "抖音续火花助手测试邮件", &body).await?;
        self.log("info", "测试邮件已发送成功");
        Ok(json!({"ok":true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use douyin_xuhuohua_helper::core::history::SendCounts;
    #[tokio::test]
    async fn first_login_commands_persist_and_schedule_one_default_account() {
        for method in ["ensureLogin", "extractQr", "showDouyin"] {
            let (dir, rt) = fixture();
            assert!(rt.cfg().accounts.is_empty());
            // No AppHandle in this fixture. The native boundary is exercised in offline_lifecycle.
            let result = rt.invoke(method, json!({"accountId":""})).await;
            assert_eq!(result["error"], "抖音窗口不可用");
            let saved = config::load_config(dir.path());
            assert_eq!(saved.accounts.len(), 1);
            let acct = &saved.accounts[0];
            assert_eq!(acct.name, "账号1");
            assert_eq!(saved.active_account_id, acct.id);
            assert_eq!(rt.cfg().active_account_id, acct.id);
            assert_eq!(rt.live(&acct.id).state.lock().unwrap().timers_generation, 1);
            rt.invoke(method, json!({})).await;
            assert_eq!(rt.cfg().accounts.len(), 1);
            assert_eq!(rt.cfg().active_account_id, acct.id);
        }
    }

    #[tokio::test]
    async fn concurrent_manual_click_reports_busy_without_starting_a_second_scan() {
        let (_dir, rt) = fixture();
        let account = rt.invoke("addAccount", json!({})).await;
        let id = account["account"]["id"].as_str().unwrap();
        let _guard = rt.parse.begin(id, "自动", 0).await.unwrap();
        let result = rt.invoke("parseFriends", json!({"accountId":id})).await;
        assert_eq!(
            result,
            json!({"ok":false,"busy":true,"error":engine::PARSE_BUSY})
        );
    }

    #[tokio::test]
    async fn first_login_clicks_recheck_under_the_writer_lock() {
        let (_dir, rt) = fixture();
        assert_eq!(
            rt.invoke("parseFriends", json!({})).await["error"],
            "账号不存在"
        );
        let lock = rt.edits.lock().await;
        tokio::join!(
            biased;
            rt.invoke("ensureLogin", json!({})),
            rt.invoke("showDouyin", json!({})),
            rt.invoke("extractQr", json!({})),
            async { drop(lock) }
        );
        assert_eq!(rt.cfg().accounts.len(), 1);
        assert_eq!(rt.cfg().accounts[0].name, "账号1");
    }

    #[tokio::test]
    async fn e6_close_and_stale_ui_save_keep_original_ciphertext_and_new_bounds() {
        let (dir, rt) = fixture();
        let file = dir.path().join("config.json");
        for cipher in ["enc:opaque", "dpapi:!"] {
            fs::write(
                &file,
                json!({"smtpPass":cipher,"closeBehavior":"exit","lowMemoryMode":false}).to_string(),
            )
            .unwrap();
            let rt = Runtime::new(rt.paths.clone(), rt.logs.clone(), None);
            let ui = rt.invoke("getConfig", json!({})).await;
            assert_eq!(ui["appVersion"], env!("CARGO_PKG_VERSION"));
            assert_eq!(ui["smtpPass"], "");
            assert_eq!(ui["smtpPassUndecryptable"], true);
            assert!(!ui.to_string().contains(cipher));
            assert_eq!(ui["lowMemoryMode"], false);
            let bounds = json!({"x":-50,"y":0,"width":1280,"height":920,"maximized":true});
            rt.save_win_bounds(bounds.clone()).await.unwrap();
            assert_eq!(rt.invoke("getConfig", json!({})).await["winBounds"], bounds);
            assert_eq!(
                rt.invoke("saveConfig", json!({"config":ui})).await,
                json!({"ok":true})
            );
            let disk: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            assert_eq!(disk["winBounds"], bounds);
            assert_eq!(disk["closeBehavior"], "exit");
            assert_eq!(disk["smtpPass"], cipher);
            for key in ["smtpPassEnc", "smtpPassUndecryptable", "appVersion"] {
                assert!(disk.get(key).is_none());
            }
        }
    }

    #[tokio::test]
    async fn history_envelope_and_account_scoped_clear_match_calendar() {
        let (_dir, rt) = fixture();
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-01T09:00:00+08:00").unwrap();
        for id in ["a", "b"] {
            rt.history
                .lock()
                .unwrap()
                .record_send_history_at(
                    id,
                    SendCounts {
                        ok: 2,
                        fail: 1,
                        total: 4,
                        skipped: 1,
                    },
                    now,
                )
                .unwrap();
        }
        let a = json!({"accountId":"a"});
        let expected = json!({"history":{"2026-10-01":{"ok":2,"fail":1,"total":4,"skipped":1,"status":"fail","at":"2026-10-01T01:00:00.000Z"}}});
        assert_eq!(rt.invoke("getSendHistory", a.clone()).await, expected);
        assert_eq!(
            rt.invoke("clearSendHistory", a.clone()).await,
            json!({"ok":true})
        );
        assert_eq!(rt.invoke("getSendHistory", a).await, json!({"history":{}}));
        assert_eq!(
            rt.invoke("getSendHistory", json!({"accountId":"b"})).await,
            expected
        );
    }

    #[tokio::test]
    async fn account_state_and_command_result_contracts() {
        let (_dir, rt) = fixture();
        let added = rt.invoke("addAccount", json!({})).await;
        let a = json!({"accountId":added["account"]["id"]});
        assert_eq!(
            rt.invoke("getAccountState", a.clone()).await,
            json!({"loggedIn":null,"offline":false,"friends":[]})
        );
        assert_eq!(
            rt.invoke("detectLogin", a.clone()).await,
            json!({"loggedIn":false})
        );
        assert_eq!(rt.invoke("hideDouyin", a.clone()).await, json!({"ok":true}));
        for name in ["ensureLogin", "extractQr", "showDouyin", "parseFriends"] {
            assert_eq!(
                rt.invoke(name, a.clone()).await,
                json!({"ok":false,"error":"抖音窗口不可用"})
            );
        }
        assert_eq!(
            rt.invoke("sendNow", a.clone()).await,
            json!({"ok":false,"error":"未选择任何好友"})
        );
        let mem = rt.invoke("memoryStats", json!({})).await;
        assert!(mem["main"]["workingSetMb"].is_number() && mem["webviewCount"].is_number());
        let readback = rt.invoke("getAutoStart", json!({})).await;
        assert_eq!(
            readback,
            json!({"configEnabled":false,"openAtLogin":false,"execPath":"","appPath":exe().unwrap()})
        );
        let second = rt.invoke("addAccount", json!({})).await;
        let _third = rt.invoke("addAccount", json!({})).await;
        assert_eq!(
            rt.invoke(
                "removeAccount",
                json!({"accountId":second["account"]["id"]})
            )
            .await,
            json!({"ok":true})
        );
        assert_eq!(rt.cfg().active_account_id, a["accountId"]);
    }

    #[tokio::test]
    async fn ui_invoke_roundtrip_isolated() {
        let (dir, rt) = fixture();
        let data = dir.path();
        let add = rt.invoke("addAccount", json!({})).await;
        let id = add["account"]["id"].as_str().unwrap();
        let a = json!({"accountId":id});
        assert_eq!(
            rt.invoke("renameAccount", json!({"accountId":id,"name":" 第一 " }))
                .await["ok"],
            true
        );
        assert_eq!(
            rt.invoke(
                "saveTargets",
                json!({"accountId":id,"targets":["A",{"nickname":" A "},{"nickname":"B"}]})
            )
            .await["ok"],
            true
        );
        let mut c = rt.invoke("getConfig", Value::Null).await;
        assert_eq!(c["accounts"][0]["name"], "第一");
        assert_eq!(c["accounts"][0]["targets"].as_array().unwrap().len(), 2);
        assert_eq!(c["appVersion"], version());
        assert_eq!(c["lowMemoryMode"], true);
        c["autoStart"] = json!(true);
        assert_eq!(
            rt.invoke("saveConfig", json!({"config":c})).await["ok"],
            true
        );
        let autostart = rt.invoke("getAutoStart", Value::Null).await;
        assert_eq!(autostart["configEnabled"], true);
        assert_eq!(autostart["openAtLogin"], true);
        assert_eq!(autostart["execPath"], autostart["appPath"]);
        c["smtpPass"] = json!("enc:unreadable-fixture");
        fs::write(data.join("config.json"), c.to_string()).unwrap();
        let rt = Runtime::new(rt.paths.clone(), rt.logs.clone(), None);
        let mut c = rt.invoke("getConfig", Value::Null).await;
        assert_eq!(c["smtpPassUndecryptable"], true);
        assert_eq!(c["smtpPass"], "");
        assert!(c.get("smtpPassEnc").is_none());
        c["uiParticles"] = json!(true);
        c["smtpPassEnc"] = json!("enc:ignored");
        assert_eq!(
            rt.invoke("saveConfig", json!({"config":c})).await["ok"],
            true
        );
        let disk: Value =
            serde_json::from_slice(&fs::read(data.join("config.json")).unwrap()).unwrap();
        assert_eq!(disk["smtpPass"], "enc:unreadable-fixture");
        assert!(disk.get("smtpPassEnc").is_none() && disk.get("smtpPassUndecryptable").is_none());
        assert_eq!(rt.invoke("sendTestEmail",json!({})).await["error"],"SMTP 未配置：缺少 SMTP服务器(smtpHost)、发件账号(smtpUser)、SMTP授权码(smtpPass)、收件邮箱(smtpTo)，请先在设置里填写再试。");
        let task = rt.invoke("generateTask", json!({"time":"7:30"})).await;
        assert_eq!(task["file"], json!(data.join("install-task.bat")));
        assert!(task["create"].as_str().unwrap().contains("/ST 07:30"));
        assert!(data.join("install-task.bat").is_file());
        rt.history
            .lock()
            .unwrap()
            .record_send_history(
                id,
                SendCounts {
                    ok: 1,
                    total: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            rt.invoke("getSendHistory", a.clone()).await["history"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(rt.invoke("clearSendHistory", a.clone()).await["ok"], true);
        assert_eq!(
            rt.invoke("getSendHistory", a.clone()).await,
            json!({"history":{}})
        );
        let add = rt.invoke("addAccount", Value::Null).await;
        let other = add["account"]["id"].as_str().unwrap();
        assert_eq!(rt.invoke("setActiveAccount", a.clone()).await["ok"], true);
        for key in [id, other] {
            fs::create_dir_all(rt.paths.partition(key).unwrap()).unwrap();
            friends::save_cached_friends(data, key, &[json!({"nickname":"A"})]).unwrap();
            rt.sent.lock().unwrap().mark_sent(key, "A").unwrap();
        }
        assert_eq!(
            rt.invoke("getAccountState", a.clone()).await["friends"][0]["sentToday"],
            true
        );
        assert_eq!(rt.invoke("logout", a.clone()).await["ok"], true);
        assert!(!rt.paths.partition(id).unwrap().exists());
        assert!(friends::load_cached_friends(data, id).is_empty());
        assert!(rt.sent.lock().unwrap().was_sent_today(id, "A"));
        assert_eq!(rt.invoke("removeAccount", a).await["ok"], true);
        assert!(!rt.sent.lock().unwrap().was_sent_today(id, "A"));
        assert!(rt.sent.lock().unwrap().was_sent_today(other, "A"));
        assert!(rt.paths.partition(other).unwrap().is_dir());
        assert_eq!(friends::load_cached_friends(data, other).len(), 1);
        let c = config::load_config(data);
        assert_eq!(c.accounts.len(), 1);
        assert_eq!(c.active_account_id, other);
        assert!(c.ui_particles && c.smtp_pass_undecryptable);
    }
}
