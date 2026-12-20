use super::*;
use chrono::Local;
use douyin_xuhuohua_helper::core::{
    history::today_str,
    schedule::{build_friend_schedule, next_time, second_slot_order_conflicts, SlotItem},
};
use std::time::Duration;
use tokio::time::{sleep_until, Instant};

const PREPARE_BEFORE_MS: u64 = 300_000;
const IDLE: Duration = Duration::from_secs(60);
struct Slot {
    time: String,
    context: &'static str,
    args: Value,
}

impl Runtime {
    pub fn reschedule_all(&self) {
        let cfg = self.cfg();
        for a in &cfg.accounts {
            self.schedule_account(&a.id, a)
        }
    }
    pub(super) fn schedule_account(&self, id: &str, acct: &Account) {
        let live = self.live(id);
        let mut st = live.state.lock().unwrap();
        st.clear_timers();
        if !acct.auto || live.cancelled() || acct.targets.is_empty() {
            return;
        }
        let plan = build_friend_schedule(acct);
        let mut slots: Vec<_> = plan
            .friends
            .into_iter()
            .map(|f| Slot {
                time: f.time,
                context: "好友独立定时",
                args: json!({"targets":[f.nick]}),
            })
            .collect();
        if !plan.global_nicks.is_empty() {
            slots.push(Slot {
                time: acct.time.clone(),
                context: "全局统一时间自动发送",
                args: json!({"targets":plan.global_nicks}),
            })
        }
        if acct.second_time_enabled && !acct.second_time.is_empty() {
            let items: Vec<_> = slots
                .iter()
                .map(|s| SlotItem {
                    label: format!("{} {}", s.context, s.time),
                    time: s.time.clone(),
                })
                .collect();
            let conflicts = second_slot_order_conflicts(&acct.second_time, &items);
            if !conflicts.is_empty() {
                self.log(
                    "warn",
                    &format!(
                        "第二时段 {} 与 {} 次序冲突，可能重复发送（含跨午夜紧邻）",
                        acct.second_time,
                        conflicts.join("、")
                    ),
                );
            }
            slots.push(Slot {
                time: acct.second_time.clone(),
                context: "第二时段兜底补发",
                args: json!({"skipSentToday":true}),
            })
        }
        let generation = st.timers_generation;
        for slot in slots {
            let rt = self.clone();
            let id = id.to_string();
            let handle = tokio::spawn(async move { rt.daily(&id, generation, slot).await });
            st.timers.push(handle.abort_handle());
        }
    }

    async fn daily(&self, id: &str, generation: u64, slot: Slot) {
        let live = self.live(id);
        loop {
            if live.cancelled() || live.state.lock().unwrap().timers_generation != generation {
                return;
            }
            let now = Local::now().naive_local();
            let wait = (next_time(&slot.time, now) - now)
                .to_std()
                .unwrap_or_default()
                .max(Duration::from_millis(1));
            let due = Instant::now() + wait;
            let prep = Duration::from_millis(PREPARE_BEFORE_MS);
            if wait > prep {
                sleep_until(due - prep).await;
                let launch = {
                    let mut st = live.state.lock().unwrap();
                    if st.timers_generation != generation || live.cancelled() {
                        return;
                    }
                    let launch = st.warm_until.is_none_or(|t| t < due);
                    st.warm_until = Some(st.warm_until.map_or(due, |t| t.max(due)));
                    st.cancel_idle();
                    launch
                };
                if launch {
                    let rt = self.clone();
                    let key = id.to_owned();
                    tokio::spawn(async move {
                        rt.prepare_for_send(&key, generation).await;
                    });
                }
            }
            sleep_until(due).await;
            // Do not cancel an in-flight send when a config edit aborts the sleeping timer.
            let rt = self.clone();
            let key = id.to_string();
            let args = slot.args.clone();
            let context = slot.context;
            let fire = tokio::spawn(async move {
                let live = rt.live(&key);
                {
                    let mut st = live.state.lock().unwrap();
                    if st.timers_generation != generation || live.cancelled() {
                        return;
                    }
                    st.auto_run_stamp = today_str();
                }
                rt.run_send(&key, args, context).await;
            });
            if fire.await.is_err() {
                self.log("error", "定时任务异常退出")
            }
        }
    }
    async fn prepare_for_send(&self, id: &str, generation: u64) {
        let live = self.live(id);
        if live.cancelled() || live.state.lock().unwrap().timers_generation != generation {
            return;
        }
        if let Err(e) = self.parse_friends(id, "预刷新").await {
            self.log("warn", &format!("预刷新失败 {e}"))
        }
    }

    pub fn can_reclaim(&self, id: &str, generation: u64) -> bool {
        let live = self.live(id);
        let st = live.state.lock().unwrap();
        !live.cancelled()
            && !st.send_busy
            && st.idle_generation == generation
            && st.warm_until.is_none_or(|t| t <= Instant::now())
    }
    #[cfg(all(test, feature = "webview-tests"))]
    pub async fn reclaim_now(&self, id: &str) {
        let gen = self.live(id).state.lock().unwrap().idle_generation;
        web::idle(self.app().unwrap(), id, self.cfg().low_memory_mode, gen)
            .await
            .unwrap()
    }
    pub fn schedule_idle_reclaim(&self, id: &str) {
        let live = self.live(id);
        let mut st = live.state.lock().unwrap();
        st.cancel_idle();
        if live.cancelled() || st.send_busy {
            return;
        }
        let generation = st.idle_generation;
        let deadline = st
            .warm_until
            .unwrap_or_else(Instant::now)
            .max(Instant::now())
            + IDLE;
        let rt = self.clone();
        let key = id.to_owned();
        let task = tauri::async_runtime::spawn(async move {
            sleep_until(deadline).await;
            if !rt.can_reclaim(&key, generation) {
                return;
            }
            let live = rt.live(&key);
            let Ok(_guard) = live.operations.try_write() else {
                return;
            };
            {
                let mut st = live.state.lock().unwrap();
                if st.idle_generation != generation {
                    return;
                }
                // A subsequent operation must finish or wait for a native transition, never abort it midway.
                st.idle.take();
            }
            let low = rt.cfg().low_memory_mode;
            if !low
                && (rt.login(&key) != Some(true)
                    || !rt.account(&key).is_ok_and(|a| a.network_mode == "auto"))
            {
                return;
            }
            if let Ok(app) = rt.app() {
                if let Err(e) = web::idle(app, &key, low, generation).await {
                    rt.log("warn", &format!("空闲回收失败 {e}"))
                }
            }
        });
        st.idle = Some(task.inner().abort_handle());
    }
    pub async fn run_auto_batch(&self) {
        for a in self.cfg().accounts {
            if a.targets.is_empty() {
                continue;
            }
            let live = self.live(&a.id);
            {
                let mut st = live.state.lock().unwrap();
                let today = today_str();
                if live.cancelled() || st.auto_run_stamp == today {
                    continue;
                }
                st.auto_run_stamp = today;
            }
            self.run_send(&a.id, json!({}), "自动发送").await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn prepare_then_run_and_rearm() {
        use chrono::TimeDelta;
        use tokio::time::advance;
        let (_d, rt) = fixture();
        let time = (Local::now() + TimeDelta::minutes(11))
            .format("%H:%M")
            .to_string();
        let mut a = Account {
            id: "clock".into(),
            auto: true,
            time,
            targets: vec![json!("A")],
            ..Default::default()
        };
        rt.config.lock().unwrap().accounts.push(a.clone());
        rt.schedule_account("clock", &a);
        let live = rt.live("clock");
        tokio::task::yield_now().await;
        advance(Duration::from_secs(7 * 60)).await;
        tokio::task::yield_now().await;
        assert!(live.state.lock().unwrap().warm_until.is_some());
        assert!(rt
            .history
            .lock()
            .unwrap()
            .get_send_history("clock")
            .is_empty());
        advance(Duration::from_secs(5 * 60)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await
        }
        assert!(!live.state.lock().unwrap().auto_run_stamp.is_empty());
        assert!(!rt
            .history
            .lock()
            .unwrap()
            .get_send_history("clock")
            .is_empty());
        assert!(!live.state.lock().unwrap().timers[0].is_finished());
        a.auto = false;
        rt.schedule_account("clock", &a);
        assert!(live.state.lock().unwrap().warm_until.is_none());
    }
    #[tokio::test]
    async fn schedule_replacement_and_auto_skip() {
        let (_d, rt) = fixture();
        let mut a = Account {
            id: "abc".into(),
            auto: true,
            targets: vec![json!("A"), json!({"nickname":"B","time":"23:00"})],
            second_time_enabled: true,
            ..Default::default()
        };
        rt.config.lock().unwrap().accounts.push(a.clone());
        rt.schedule_account("abc", &a);
        let live = rt.live("abc");
        {
            let mut st = live.state.lock().unwrap();
            assert_eq!(st.timers.len(), 3);
            st.auto_run_stamp = today_str();
        }
        rt.run_auto_batch().await;
        assert!(rt
            .history
            .lock()
            .unwrap()
            .get_send_history("abc")
            .is_empty());
        a.auto = false;
        rt.schedule_account("abc", &a);
        let mut st = live.state.lock().unwrap();
        assert!(st.timers.is_empty());
        assert_eq!(st.timers_generation, 2);
        st.send_busy = true;
        drop(st);
        assert!(!rt.can_reclaim("abc", 0));
    }
}
