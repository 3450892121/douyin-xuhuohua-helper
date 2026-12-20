use super::*;
use std::time::Duration;
use tokio::{
    sync::{watch, OwnedMutexGuard, RwLock},
    task::AbortHandle,
    time::{timeout, Instant},
};

#[derive(Default)]
pub(super) struct FriendParseGate(Mutex<HashMap<String, std::sync::Weak<AsyncMutex<()>>>>);
impl FriendParseGate {
    // The owned guard releases exactly the acquired mutex even on error, abort or timeout.
    pub async fn begin(&self, id: &str, _via: &str, wait_ms: u64) -> Option<OwnedMutexGuard<()>> {
        let lock = {
            let mut map = self.0.lock().unwrap();
            map.retain(|_, l| l.strong_count() > 0);
            let slot = map.entry(id.into()).or_default();
            slot.upgrade().unwrap_or_else(|| {
                let l = Arc::new(AsyncMutex::default());
                *slot = Arc::downgrade(&l);
                l
            })
        };
        if wait_ms == 0 {
            lock.try_lock_owned().ok()
        } else {
            timeout(Duration::from_millis(wait_ms), lock.lock_owned())
                .await
                .ok()
        }
    }
}

#[derive(Default)]
pub(super) struct AccountState {
    pub friends: Vec<Value>,
    pub last_login: Option<bool>,
    pub auto_parsed: bool,
    pub send_busy: bool,
    pub auto_run_stamp: String,
    pub timers_generation: u64,
    pub timers: Vec<AbortHandle>,
    pub idle: Option<AbortHandle>,
    pub idle_generation: u64,
    pub warm_until: Option<Instant>,
}
impl AccountState {
    pub fn clear_timers(&mut self) {
        self.timers_generation += 1;
        for task in self.timers.drain(..) {
            task.abort()
        }
        self.warm_until = None;
    }
    pub fn cancel_idle(&mut self) {
        self.idle_generation += 1;
        if let Some(timer) = self.idle.take() {
            timer.abort()
        }
    }
}
#[derive(Default)]
pub(super) struct Live {
    pub state: Mutex<AccountState>,
    // Only successful non-empty cache writes notify readers, never a disk cache load.
    pub friend_updates: watch::Sender<usize>,
    pub cancelled: watch::Sender<bool>,
    pub operations: RwLock<()>,
}
impl Live {
    pub fn cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }
    pub async fn stop_signal(&self) {
        let mut rx = self.cancelled.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }
    pub fn cancel_idle(&self) {
        self.state.lock().unwrap().cancel_idle()
    }
    pub fn stop(&self) {
        self.cancelled.send_replace(true);
        let mut s = self.state.lock().unwrap();
        s.clear_timers();
        s.cancel_idle();
    }
}

#[derive(Default)]
pub struct LoginState {
    pub chat_go_once: bool,
    pub on_chat: bool,
    pub nav_at: Option<Instant>,
    pub false_since: Option<Instant>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum LoginAction {
    Accept,
    Wait,
    Home,
    Chat,
}
impl LoginState {
    pub fn navigate(&mut self, on_chat: bool, now: Instant) {
        self.nav_at = Some(now);
        self.on_chat = on_chat;
        self.false_since = None;
    }
    pub fn update(&mut self, ok: bool, now: Instant) -> LoginAction {
        if ok {
            self.false_since = None;
            if !self.on_chat {
                return LoginAction::Chat;
            }
            self.chat_go_once = true;
            return LoginAction::Accept;
        }
        if self.on_chat {
            if self
                .nav_at
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(4))
            {
                return LoginAction::Wait;
            }
            if self.chat_go_once {
                let start = *self.false_since.get_or_insert(now);
                if now.duration_since(start) <= Duration::from_secs(45) {
                    return LoginAction::Wait;
                }
                self.chat_go_once = false;
                self.false_since = None;
                return LoginAction::Home;
            }
        }
        LoginAction::Accept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn parse_gate_drop_timeout_and_handoff() {
        let gate = FriendParseGate::default();
        let g = gate.begin("a", "手动", 0).await.unwrap();
        assert!(gate.begin("b", "手动", 0).await.is_some());
        assert!(gate.begin("a", "自动", 0).await.is_none());
        assert!(gate.begin("a", "超时", 100).await.is_none());
        assert!(gate.begin("a", "自动", 0).await.is_none());
        let (_, next) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                drop(g)
            },
            gate.begin("a", "预刷新", 20000)
        );
        assert!(next.is_some());
        assert!(gate.begin("a", "自动", 0).await.is_none());
        drop(next);
        assert!(gate.begin("a", "手动", 0).await.is_some());
    }
    #[test]
    fn continuous_false_only() {
        use LoginAction::*;
        let t = Instant::now();
        let at = |n| t + Duration::from_secs(n);
        let mut s = LoginState::default();
        s.navigate(true, t);
        assert_eq!(s.update(false, at(3)), Wait);
        assert_eq!(s.update(true, at(4)), Accept);
        assert_eq!(s.update(false, at(5)), Wait);
        assert_eq!(s.update(false, at(50)), Wait);
        assert_eq!(s.update(true, at(51)), Accept);
        assert_eq!(s.update(false, at(52)), Wait);
        assert!(s.chat_go_once);
        assert_eq!(s.update(false, at(98)), Home);
        assert!(!s.chat_go_once);
    }
}
