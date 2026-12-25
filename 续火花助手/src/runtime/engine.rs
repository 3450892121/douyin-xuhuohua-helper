use super::*;
use douyin_xuhuohua_helper::core::{history::SendCounts, notify::send_email};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

pub(super) const PARSE_BUSY: &str = "好友列表正在读取中，请稍候再试";

// Subscribe before the first DOM read, so a bridge update racing its empty reply is not lost.
// The caller keeps the per-account parse gate and cancellation guard throughout both attempts.
async fn read_with_retry<F>(live: &Live, mut read: impl FnMut() -> F) -> Reply<usize>
where
    F: std::future::Future<Output = Reply<Option<usize>>>,
{
    let mut updates = live.friend_updates.subscribe();
    if let Some(n) = read().await? {
        return Ok(n);
    }
    if let Ok(Ok(())) = timeout(Duration::from_millis(2500), updates.changed()).await {
        return Ok(*updates.borrow());
    }
    if let Some(n) = read().await? {
        return Ok(n);
    }
    if updates.has_changed().unwrap_or(false) {
        return Ok(*updates.borrow());
    }
    Err("两次解析结果为空（已保留原有好友列表）".into())
}

async fn resolve_with_refresh<F, Fut>(
    name: &str,
    rows: &[Value],
    refreshed: &mut bool,
    refresh: F,
) -> Result<String, String>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Option<Vec<Value>>>,
{
    let first = friends::resolve_send_target_id(name, rows);
    if !first.ambiguous {
        return Ok(first.id);
    }
    if first.reason != "请填写有效昵称" && !*refreshed {
        *refreshed = true;
        if let Some(fresh_rows) = refresh(first.reason.clone()).await {
            return crate::target::resolve(name, &fresh_rows);
        }
    }
    Err(format!("{}，已拒绝发送", first.reason))
}

// A WebView failure detail can echo the editor contents. Only redact the log copy.
fn send_error_for_log(detail: &str, message: &str) -> String {
    let text = message.trim();
    if text.is_empty() {
        return detail.to_owned();
    }
    detail.replace(text, "[已隐藏]")
}

fn random_between(lo: u64, hi: u64) -> u64 {
    if hi <= lo {
        return lo;
    }
    // Use the 48 random high bits, excluding UUID version and variant bits.
    let n = Uuid::new_v4().as_u128() >> 80;
    lo + ((n * (hi as u128 - lo as u128 + 1)) >> 48) as u64
}
fn nick(t: &Value) -> &str {
    t.as_str()
        .or_else(|| t["nickname"].as_str())
        .unwrap_or_default()
}

impl Runtime {
    pub(super) fn auto_parse(&self, id: &str) {
        let live = self.live(id);
        {
            let mut st = live.state.lock().unwrap();
            if st.auto_parsed
                || st.send_busy
                || live.cancelled()
                || st
                    .warm_until
                    .is_some_and(|t| t > tokio::time::Instant::now())
            {
                return;
            }
            st.auto_parsed = true;
        }
        let rt = self.clone();
        let id = id.to_owned();
        tauri::async_runtime::spawn(async move {
            sleep(Duration::from_millis(600)).await;
            if live.cancelled() {
                return;
            }
            if let Err(e) = rt.parse_friends(&id, "自动").await {
                live.state.lock().unwrap().auto_parsed = false;
                if e != PARSE_BUSY {
                    rt.log("warn", &format!("自动读取好友失败 {e}"));
                }
            }
        });
    }
    pub async fn parse_friends(&self, id: &str, via: &str) -> Reply<usize> {
        let live = self.live(id);
        let _ops = live.operations.read().await;
        if live.cancelled() {
            return Err("账号已取消".into());
        }
        // A login notification only fills an empty cache. Never compete with a
        // manual scan or the scheduled pre-refresh just to reload the same rows.
        if via == "自动" {
            let cached = self.rows(id);
            if !cached.is_empty() {
                return Ok(cached.len());
            }
        }
        let wait = if via == "预刷新" { 20_000 } else { 0 };
        let _guard = self.parse.begin(id, via, wait).await.ok_or(PARSE_BUSY)?;
        if live.cancelled() || live.state.lock().unwrap().send_busy {
            return Err("发送中，请稍候再试".into());
        }
        let app = self.app()?;
        live.cancel_idle();
        let result = async {
            // Finish creating the window and installing its guards before allowing cancellation.
            web::connect(app, id, false).await?;
            tokio::select! {
                _ = live.stop_signal() => Err("读取已取消".into()),
                result = async {
                    let generation = web::chat_ready(app, id).await?;
                    self.wait_for_login(id).await?;
                    self.refresh_friends_in_session(app, id, generation, &live).await
                } => result,
            }
        }
        .await;
        if result.is_ok() {
            live.state.lock().unwrap().auto_parsed = true
        }
        self.schedule_idle_reclaim(id);
        result
    }

    // Both callers already hold the per-account parse gate.
    async fn refresh_friends_in_session(
        &self,
        app: &AppHandle,
        id: &str,
        generation: Uuid,
        live: &Live,
    ) -> Reply<usize> {
        read_with_retry(live, || async {
            if !web::same_session(app, id, generation) {
                return Err("账号或页面状态已改变，停止读取".into());
            }
            web::read_list(app, id).await
        })
        .await
    }

    async fn wait_for_login(&self, id: &str) -> Reply {
        let app = self.app()?;
        timeout(Duration::from_secs(30), async {
            loop {
                if !web::exists(app, id) {
                    return Err("抖音窗口不可用".into());
                }
                if web::probe(app, id).await == Some(true) && web::confirm_login(app, id, true) {
                    return Ok(());
                }
                sleep(Duration::from_millis(750)).await;
            }
        })
        .await
        .map_err(|_| "未登录".to_string())?
    }

    async fn send_ready(&self, id: &str) -> Reply<Uuid> {
        let app = self.app()?;
        let generation = web::chat_ready(app, id).await?;
        if web::probe(app, id).await == Some(false) {
            sleep(Duration::from_secs(3)).await;
            if web::probe(app, id).await == Some(false) {
                return Err("未登录".into());
            }
        }
        self.wait_for_login(id).await?;
        Ok(generation)
    }

    pub(crate) async fn run_send(&self, id: &str, args: Value, context: &str) -> Value {
        let live = self.live(id);
        live.cancel_idle();
        let result = {
            let _serial = self.queue.lock().await;
            let _ops = live.operations.read().await;
            if live.cancelled() {
                return json!({"ok":false,"error":"发送已取消"});
            }
            let Ok(acct) = self.account(id) else {
                return json!({"ok":false,"error":"账号不存在"});
            };
            {
                let mut st = live.state.lock().unwrap();
                st.cancel_idle();
                st.send_busy = true;
            }
            let r = self.run_send_now(&acct, &args, &live).await;
            live.state.lock().unwrap().send_busy = false;
            if !live.cancelled() {
                self.push_friends(id);
                self.schedule_idle_reclaim(id);
            }
            r
        };
        if !live.cancelled() {
            self.notify_problems(id, &result, context).await
        }
        result
    }
    fn record(&self, id: &str, c: SendCounts) {
        if self
            .history
            .lock()
            .unwrap()
            .record_send_history(id, c)
            .is_err()
        {
            self.log("error", "发送日历写入失败")
        }
    }
    async fn run_send_now(&self, acct: &Account, args: &Value, live: &Live) -> Value {
        let id = &acct.id;
        let rows = args["targets"].as_array().unwrap_or(&acct.targets);
        let mut targets = friends::dedupe_targets(rows);
        if targets.len() != rows.len() {
            self.log("warn", "发送目标含重复或无效昵称，已按人去重")
        }
        if targets.is_empty() {
            return json!({"ok":false,"error":"未选择任何好友"});
        }
        let mut c = SendCounts {
            total: targets.len() as i64,
            ..Default::default()
        };
        let default_message = args["message"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| (!acct.message.is_empty()).then_some(acct.message.as_str()))
            .unwrap_or("顺手续个火花")
            .to_string();
        if acct.skip_sent_today || args["skipSentToday"] == true {
            let log = self.sent.lock().unwrap();
            targets.retain(|t| !log.was_sent_today(id, nick(t)));
        }
        c.skipped = c.total - targets.len() as i64;
        if targets.is_empty() {
            self.record(id, c);
            return json!({"ok":true,"done":0,"failed":0,"fails":[]});
        }
        let batch_messages = pick_batch_messages(
            &default_message,
            &self.cfg().quick_messages,
            targets.len(),
            acct.random_message,
        );
        // Serialize scrolling and sending on this account, including a pre-read still in progress.
        let _gate = tokio::select! {
            _=live.stop_signal()=>None,
            g=self.parse.begin(id,"发送",185_000)=>g
        };
        let ready = async {
            if _gate.is_none() || live.cancelled() {
                return Err("好友列表仍在读取或任务已取消".to_string());
            }
            web::connect(self.app()?, id, false)
                .await
                .map_err(|_| "抖音窗口不可用".to_string())?;
            tokio::select! {
                _=live.stop_signal()=>Err("发送已取消".into()),
                result=self.send_ready(id)=>result
            }
        }
        .await;
        let generation = match ready {
            Ok(g) => g,
            Err(e) => {
                c.fail = targets.len() as i64;
                self.record(id, c);
                self.log("error", &format!("发送失败 {e}"));
                let why = if e == "未登录" {
                    format!("当前未登录（{} 个目标被跳过）", c.fail)
                } else {
                    format!("{e}（{} 个目标未发送）", c.fail)
                };
                return json!({"ok":false,"error":e,"fails":[why]});
            }
        };
        let mut fails = vec![];
        let mut refreshed_on_ambiguity = false;
        for (i, t) in targets.iter().enumerate() {
            let name = nick(t);
            let msg = &batch_messages[i];
            let result = tokio::select! {
                biased;
                _=live.stop_signal()=>Err("发送已取消".into()),
                v = self.send_target(id, generation, name, msg, live, &mut refreshed_on_ambiguity) => v
            };
            match result {
                Ok(()) => {
                    c.ok += 1;
                    if self.sent.lock().unwrap().mark_sent(id, name).is_err() {
                        self.log("error", "发送成功，发送记录落盘失败")
                    }
                }
                Err(e) => {
                    {
                        let e = send_error_for_log(&e, msg);
                        self.log("warn", &format!("[{id}] 发送失败 {name}: {e}"));
                    }
                    fails.push(format!("{name}: {e}"));
                    if live.cancelled()
                        || !self
                            .app()
                            .is_ok_and(|app| web::same_session(app, id, generation))
                    {
                        fails.extend(
                            targets[i + 1..]
                                .iter()
                                .map(|r| format!("{}: 账号或页面状态已改变，停止发送", nick(r))),
                        );
                        break;
                    }
                }
            }
            if i + 1 < targets.len() {
                let delay = if acct.random_interval {
                    random_between(acct.interval_ms, acct.interval_max_ms)
                } else {
                    acct.interval_ms
                };
                tokio::select! {_=live.stop_signal()=>{},_=sleep(Duration::from_millis(delay))=>{}}
            }
        }
        c.fail = fails.len() as i64;
        self.record(id, c);
        self.log("info", &format!("队列完成，成功 {}，失败 {}", c.ok, c.fail));
        json!({"ok":!live.cancelled(),"done":c.ok,"failed":c.fail,"fails":fails})
    }

    async fn send_target(
        &self,
        id: &str,
        generation: Uuid,
        name: &str,
        text: &str,
        live: &Live,
        refreshed_on_ambiguity: &mut bool,
    ) -> Reply {
        let app = self.app()?;
        for attempt in 0..=2 {
            let target = resolve_with_refresh(
                name,
                &self.rows(id),
                refreshed_on_ambiguity,
                |reason| async move {
                    self.log(
                        "info",
                        &format!("[{id}] 目标「{name}」缓存存在同名冲突（{reason}），重新读取实时好友列表复核"),
                    );
                    match self.refresh_friends_in_session(app, id, generation, live).await {
                        Ok(n) => {
                            self.log("info", &format!("[{id}] 实时列表复核完成（{n} 条）"));
                            Some(self.rows(id))
                        }
                        Err(e) => {
                            self.log("warn", &format!("[{id}] 实时列表复核失败 {e}"));
                            None
                        }
                    }
                },
            )
            .await?;
            // A refresh may have waited for the page. Recheck before injecting the send.
            if !web::same_session(app, id, generation) || self.account(id).is_err() {
                return Err("账号或页面状态已改变，停止发送".into());
            }
            let r = web::send_one(app, id, name, text, &target).await?;
            if r.ok {
                return Ok(());
            }
            if !r.retryable || attempt == 2 {
                return Err(r.detail);
            }
            self.log("warn", &format!("发送失败，自动重试 {}/2", attempt + 1));
            sleep(Duration::from_millis(random_between(2000, 4000))).await;
        }
        unreachable!()
    }
    async fn notify_problems(&self, id: &str, r: &Value, context: &str) {
        let cfg = self.cfg();
        if !cfg.notify_on {
            return;
        }
        let Some(acct) = cfg.accounts.iter().find(|a| a.id == id) else {
            return;
        };
        let name = &acct.name;
        let (title, body) = if r["error"] == "未登录" {
            (
                "抖音登录失效",
                format!("「{name}」续火花前未登录（{context}），请打开应用重新扫码登录。"),
            )
        } else if let Some(fails) = r["fails"].as_array().filter(|v| !v.is_empty()) {
            let detail = fails
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            (
                "续火花失败",
                format!("「{name}」续火花失败明细（{context}）\n{detail}"),
            )
        } else {
            return;
        };
        match send_email(&cfg, title, &body).await {
            Ok(_) => self.log("info", &format!("提醒邮件已发送：{title}")),
            Err(_) => self.log("warn", "提醒邮件发送失败"),
        }
    }
}

fn pick_batch_messages(
    default_msg: &str,
    pool: &[String],
    count: usize,
    random_message: bool,
) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    let candidates: Vec<&str> = if random_message {
        pool.iter()
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .collect()
    } else {
        Vec::new()
    };
    if candidates.is_empty() {
        return vec![default_msg.to_owned(); count];
    }
    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        let mut deck = candidates.clone();
        for idx in (1..deck.len()).rev() {
            let swap_idx = random_between(0, idx as u64) as usize;
            deck.swap(idx, swap_idx);
        }
        for line in deck {
            out.push(line.to_owned());
            if out.len() == count {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, future::ready};
    use tokio::time::Instant;

    fn conflicting_avatars() -> [Value; 2] {
        [
            json!({"nickname":"甲","avatarUrl":"/old"}),
            json!({"nickname":"甲","avatarUrl":"/new"}),
        ]
    }

    #[test]
    fn failure_log_hides_echoed_message_and_preserves_other_details() {
        assert_eq!(
            send_error_for_log("输入失败「测试正文」 测试正文", " 测试正文 "),
            "输入失败「[已隐藏]」 [已隐藏]"
        );
        let reason = "同名好友存在不同头像，已拒绝发送";
        assert_eq!(send_error_for_log(reason, "测试正文"), reason);
        assert_eq!(send_error_for_log(reason, "   "), reason);
    }

    #[tokio::test]
    async fn stale_avatar_conflict_clears_after_one_refresh() {
        let rows = conflicting_avatars();
        let mut refreshed = false;
        let mut calls = 0;
        let result = resolve_with_refresh("甲", &rows, &mut refreshed, |reason| {
            assert_eq!(reason, "同名好友存在不同头像");
            calls += 1;
            ready(Some(vec![rows[1].clone()]))
        })
        .await;
        assert_eq!(result, Ok(String::new()));
        assert!(refreshed);
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn real_namesakes_stay_blocked_with_only_one_refresh_per_batch() {
        let rows = conflicting_avatars();
        let mut refreshed = false;
        let mut calls = 0;
        for _ in 0..2 {
            let result = resolve_with_refresh("甲", &rows, &mut refreshed, |_| {
                calls += 1;
                ready(Some(rows.to_vec()))
            })
            .await;
            assert_eq!(result, Err("同名好友存在不同头像，已拒绝发送".into()));
            assert!(refreshed);
            assert_eq!(calls, 1);
        }
    }

    #[tokio::test]
    async fn failed_refresh_preserves_refusal_and_consumes_batch_refresh() {
        let mut refreshed = false;
        let mut calls = 0;
        let result = resolve_with_refresh("甲", &conflicting_avatars(), &mut refreshed, |_| {
            calls += 1;
            ready(None)
        })
        .await;
        assert_eq!(result, Err("同名好友存在不同头像，已拒绝发送".into()));
        assert!(refreshed);
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn invalid_names_never_trigger_refresh() {
        let mut refreshed = false;
        for name in ["   ", "\u{feff}"] {
            let result = resolve_with_refresh(name, &[], &mut refreshed, |_| async {
                panic!("无效昵称不应触发重读")
            })
            .await;
            assert_eq!(result, Err("请填写有效昵称，已拒绝发送".into()));
            assert!(!refreshed);
        }
    }

    #[tokio::test]
    async fn unique_target_keeps_id_without_consuming_refresh() {
        let mut refreshed = false;
        let rows = [json!({"nickname":"甲","id":"acct-a"})];
        let result = resolve_with_refresh("甲", &rows, &mut refreshed, |_| async {
            panic!("唯一目标不应触发重读")
        })
        .await;
        assert_eq!(result, Ok("acct-a".into()));
        assert!(!refreshed);
    }

    #[tokio::test(start_paused = true)]
    async fn empty_read_retries_once_without_reusing_stale_cache() {
        let (_dir, rt) = fixture();
        let live = rt.live("a");
        rt.cache_list("a", &[json!({"nickname":"old"})]).unwrap();
        for second in [None, Some(7)] {
            let start = Instant::now();
            let calls = Cell::new(0);
            let result = read_with_retry(&live, || {
                calls.set(calls.get() + 1);
                ready(Ok(if calls.get() == 1 { None } else { second }))
            })
            .await;
            assert_eq!(calls.get(), 2);
            assert_eq!(start.elapsed(), Duration::from_millis(2500));
            if second.is_some() {
                assert_eq!(result, Ok(7));
            } else {
                assert!(result.unwrap_err().contains("两次解析结果为空"));
                assert_eq!(rt.rows("a")[0]["nickname"], "old");
                assert_eq!(
                    friends::load_cached_friends(&rt.paths.data, "a")[0]["nickname"],
                    "old"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn async_friend_fill_wakes_only_its_own_reader_and_preserves_gate() {
        let (_dir, rt) = fixture();
        let live = rt.live("a");
        let rows = [json!({"nickname":"A"}), json!({"nickname":"B"})];
        rt.cache_list("a", &rows).unwrap();
        let start = Instant::now();
        let calls = Cell::new(0);
        let (result, ()) = tokio::join!(
            async {
                let _gate = rt.parse.begin("a", "手动", 0).await.unwrap();
                read_with_retry(&live, || {
                    calls.set(calls.get() + 1);
                    ready(Ok(None))
                })
                .await
            },
            async {
                sleep(Duration::from_millis(200)).await;
                rt.cache_list("b", &rows[..1]).unwrap();
                assert!(rt.cache_list("a", &[]).is_err());
                sleep(Duration::from_millis(500)).await;
                assert!(rt.parse.begin("a", "自动", 0).await.is_none());
                // The count and contents can be identical to the previous successful write.
                rt.cache_list("a", &rows).unwrap();
            }
        );
        assert_eq!(result, Ok(2));
        assert_eq!(calls.get(), 1);
        assert_eq!(start.elapsed(), Duration::from_millis(700));
        assert!(rt.parse.begin("a", "预刷新", 0).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn read_success_and_real_errors_are_immediate_and_early_bridge_updates_count() {
        let (_dir, rt) = fixture();
        let live = rt.live("a");
        let start = Instant::now();
        for response in [Ok(Some(3)), Err("窗口已销毁".to_string())] {
            let result = read_with_retry(&live, || ready(response.clone())).await;
            assert_eq!(result, response.map(Option::unwrap));
        }
        let result = read_with_retry(&live, || {
            rt.cache_list("a", &[json!({"nickname":"A"})]).unwrap();
            ready(Ok(None))
        })
        .await;
        assert_eq!(result, Ok(1));
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn only_automatic_reads_with_cached_rows_bypass_the_gate() {
        let (_dir, rt) = fixture();
        friends::save_cached_friends(&rt.paths.data, "a", &[json!({"nickname":"A"})]).unwrap();
        let busy = rt.parse.begin("a", "手动", 0).await.unwrap();
        let other = rt.parse.begin("b", "手动", 0).await.unwrap();
        assert_eq!(rt.parse_friends("a", "自动").await, Ok(1));
        assert_eq!(rt.rows("a")[0]["nickname"], "A");
        for (id, via) in [("a", "手动"), ("a", "预刷新"), ("b", "自动")] {
            assert_eq!(
                rt.parse_friends(id, via).await.unwrap_err(),
                "好友列表正在读取中，请稍候再试"
            );
        }
        drop((busy, other));
        // An uncached account and explicit refreshes still reach the WebView.
        for (id, via) in [("a", "手动"), ("a", "预刷新"), ("b", "自动")] {
            assert_eq!(
                rt.parse_friends(id, via).await.unwrap_err(),
                "抖音窗口不可用"
            );
        }
        rt.live("a").stop();
        assert_eq!(
            rt.parse_friends("a", "自动").await.unwrap_err(),
            "账号已取消"
        );
    }

    #[tokio::test]
    async fn dedupe_skip_and_unavailable_history() {
        let (_d, rt) = fixture();
        let a = Account {
            id: "a".into(),
            targets: vec![json!("N"), json!(" N ")],
            ..Default::default()
        };
        rt.config.lock().unwrap().accounts.push(a);
        rt.sent.lock().unwrap().mark_sent("a", "N").unwrap();
        let r = rt
            .run_send("a", json!({"skipSentToday":true}), "手动")
            .await;
        assert_eq!(r, json!({"ok":true,"done":0,"failed":0,"fails":[]}));
        let r = rt
            .run_send(
                "a",
                json!({"skipSentToday":true,"targets":["N","X"," X "]}),
                "手动",
            )
            .await;
        assert_eq!(r["error"], "抖音窗口不可用");
        assert_eq!(r["fails"].as_array().unwrap().len(), 1);
        let hist = rt.history.lock().unwrap().get_send_history("a");
        assert_eq!(
            hist.values().next().unwrap().counts,
            SendCounts {
                total: 2,
                skipped: 1,
                fail: 1,
                ok: 0
            }
        );
        assert_eq!(random_between(12, 10), 12);
        for _ in 0..500 {
            assert!((2..=4).contains(&random_between(2, 4)))
        }
    }

    #[test]
    fn per_person_random_messages_avoid_duplicates_within_batch() {
        let pool: Vec<String> = vec![
            "顺手续个火花".into(),
            "   ".into(),
            "来给你添把柴".into(),
            "冒个泡，顺便续火花".into(),
            "例行续火".into(),
        ];
        assert_eq!(
            pick_batch_messages("固定文案", &pool, 3, false),
            vec!["固定文案", "固定文案", "固定文案"]
        );
        assert_eq!(
            pick_batch_messages("固定文案", &["  ".into()], 2, true),
            vec!["固定文案", "固定文案"]
        );
        for _ in 0..50 {
            let picked = pick_batch_messages("固定文案", &pool, 4, true);
            assert_eq!(picked.len(), 4);
            let unique: std::collections::HashSet<&str> =
                picked.iter().map(String::as_str).collect();
            assert_eq!(unique.len(), 4);
            assert!(!unique.contains("   "));
        }
        let wrapped = pick_batch_messages("固定文案", &pool, 6, true);
        assert_eq!(wrapped.len(), 6);
        let first_round: std::collections::HashSet<&str> =
            wrapped[..4].iter().map(String::as_str).collect();
        let second_round: std::collections::HashSet<&str> =
            wrapped[4..].iter().map(String::as_str).collect();
        assert_eq!(first_round.len(), 4);
        assert_eq!(second_round.len(), 2);
    }
}
