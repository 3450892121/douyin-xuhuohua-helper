pub mod commands;
mod engine;
pub mod logging;
mod scheduler;
pub mod single_instance;
mod state;

use crate::douyin_webview as web;
use douyin_xuhuohua_helper::core::{
    config::{self, Account, Config},
    friends,
    history::{SendHistoryStore, SendLogStore},
    schedule::RunRegistry,
};
use logging::{Logs, Paths};
use serde_json::{json, Value};
use state::{FriendParseGate, Live};
pub use state::{LoginAction, LoginState};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
};
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex as AsyncMutex;

type Reply<T = ()> = Result<T, String>;
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Clone)]
pub struct Runtime(Arc<Inner>);
pub struct Inner {
    pub paths: Paths,
    pub logs: Arc<Logs>,
    app: Option<AppHandle>,
    config: Mutex<Config>,
    registry: Mutex<Registry>,
    history: Mutex<SendHistoryStore>,
    sent: Mutex<SendLogStore>,
    live: Mutex<HashMap<String, Arc<Live>>>,
    edits: AsyncMutex<()>,
    queue: AsyncMutex<()>,
    parse: FriendParseGate,
}
impl std::ops::Deref for Runtime {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}
impl Runtime {
    pub fn new(paths: Paths, logs: Arc<Logs>, app: Option<AppHandle>) -> Self {
        let data = &paths.data;
        let config = config::load_config(data);
        Self(Arc::new(Inner {
            app,
            registry: Mutex::new(Registry::new(paths.isolated)),
            sent: Mutex::new(SendLogStore::new(data)),
            history: Mutex::new(SendHistoryStore::new(data)),
            config: Mutex::new(config),
            paths,
            logs,
            live: Mutex::default(),
            edits: AsyncMutex::default(),
            queue: AsyncMutex::default(),
            parse: FriendParseGate::default(),
        }))
    }
    fn app(&self) -> Reply<&AppHandle> {
        self.app.as_ref().ok_or_else(|| "抖音窗口不可用".into())
    }
    pub fn cfg(&self) -> Config {
        self.config.lock().unwrap().clone()
    }
    fn account(&self, id: &str) -> Reply<Account> {
        self.config
            .lock()
            .unwrap()
            .accounts
            .iter()
            .find(|a| a.id == id)
            .cloned()
            .ok_or_else(|| "账号不存在".into())
    }
    fn live(&self, id: &str) -> Arc<Live> {
        self.live
            .lock()
            .unwrap()
            .entry(id.into())
            .or_default()
            .clone()
    }
    pub fn active(&self, id: &str) -> bool {
        !self.live(id).cancelled()
    }
    pub fn log(&self, level: &str, line: &str) {
        if let Some(app) = &self.app {
            crate::log_event(app, level, line)
        } else {
            self.logs.app(level, line)
        }
    }
    pub fn emit(&self, id: &str, mut event: Value) {
        if crate::is_qr_event(&event) && self.login(id) == Some(true) {
            return;
        }
        event["accountId"] = json!(id);
        if let Some(app) = &self.app {
            crate::emit_main(app, event)
        }
    }
    pub fn login(&self, id: &str) -> Option<bool> {
        self.live(id).state.lock().unwrap().last_login
    }
    pub fn observed_login(&self, id: &str, ok: bool, on_chat: bool) {
        let live = self.live(id);
        if live.cancelled() {
            return;
        }
        {
            let mut state = live.state.lock().unwrap();
            // LoginState::update has already filtered pending and transient false reports.
            state.last_login = Some(ok);
            if !ok {
                state.auto_parsed = false
            }
        }
        self.emit(id, json!({"type":"loginState","loggedIn":ok}));
        if ok && on_chat {
            self.auto_parse(id)
        }
    }
    pub fn rows(&self, id: &str) -> Vec<Value> {
        let live = self.live(id);
        let mut st = live.state.lock().unwrap();
        if st.friends.is_empty() && !live.cancelled() {
            st.friends = friends::load_cached_friends(&self.paths.data, id);
        }
        st.friends.clone()
    }
    pub fn cache_list(&self, id: &str, rows: &[Value]) -> Reply<usize> {
        if rows.is_empty() {
            return Err("解析结果为空（已保留原有列表，未覆盖）".into());
        }
        let live = self.live(id);
        {
            let mut state = live.state.lock().unwrap();
            if live.cancelled() {
                return Err("账号正在清理".into());
            }
            friends::save_cached_friends(&self.paths.data, id, rows).map_err(err)?;
            state.friends = rows.to_vec();
            live.friend_updates.send_replace(rows.len());
        }
        self.push_friends(id);
        Ok(rows.len())
    }
    fn push_friends(&self, id: &str) {
        let rows = self.rows(id);
        if !rows.is_empty() {
            let list = self.sent.lock().unwrap().with_sent_today(id, &rows);
            self.emit(id, json!({"type":"friends","list":list}));
        }
    }
    pub fn cancel_idle(&self, id: &str) {
        self.live(id).cancel_idle()
    }
}
pub fn runtime(app: &AppHandle) -> Runtime {
    app.state::<Runtime>().inner().clone()
}

// --data-dir is a sandbox for the OS integration as well as for files.
enum Registry {
    Memory(HashMap<String, String>),
    #[cfg(not(test))]
    System(douyin_xuhuohua_helper::core::schedule::WindowsRunRegistry),
}
impl Registry {
    fn new(isolated: bool) -> Self {
        #[cfg(not(test))]
        if !isolated {
            return Self::System(douyin_xuhuohua_helper::core::schedule::WindowsRunRegistry);
        }
        let _ = isolated;
        Self::Memory(HashMap::new())
    }
}
impl RunRegistry for Registry {
    fn entries(&self) -> io::Result<Vec<(String, String)>> {
        match self {
            Self::Memory(map) => Ok(map.clone().into_iter().collect()),
            #[cfg(not(test))]
            Self::System(r) => r.entries(),
        }
    }
    fn set(&mut self, name: &str, command: &str) -> io::Result<()> {
        match self {
            Self::Memory(m) => {
                m.insert(name.into(), command.into());
                Ok(())
            }
            #[cfg(not(test))]
            Self::System(r) => r.set(name, command),
        }
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        match self {
            Self::Memory(m) => {
                m.remove(name);
                Ok(())
            }
            #[cfg(not(test))]
            Self::System(r) => r.remove(name),
        }
    }
}

#[cfg(test)]
pub(crate) fn fixture() -> (tempfile::TempDir, Runtime) {
    let dir = crate::test_support::test_dir();
    let paths = Paths::parse(["--data-dir".into(), dir.path().into()]).unwrap();
    let logs = Arc::new(Logs::new(&paths.data));
    (dir, Runtime::new(paths, logs, None))
}
