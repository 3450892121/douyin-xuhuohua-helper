use super::{
    friends::{dedupe_targets, norm_friend_nick},
    read_json,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};
use windows::{
    core::{HSTRING, PCWSTR},
    Win32::{
        Foundation::{LocalFree, HLOCAL},
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
        Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH},
    },
};

pub const PURE_TEXT_QUICK_MESSAGES: [&str; 20] = [
    "顺手续个火花",
    "来续下火花",
    "差点忘了续火花，补一个",
    "刷手机顺手给你续个火",
    "先帮你把火点上",
    "冒个泡，顺便续火花",
    "路过续一下火花，有空再聊",
    "趁还没忘先把火花续上",
    "今天火花我先续为敬",
    "例行续火，证明人还在",
    "来给你添把柴，火花可别灭了",
    "续个火花，随便回个表情就行",
    "我先续了，剩下的看你发挥",
    "今日份续火任务完成，撤了",
    "火花续上，回不回随你哈",
    "抢先一步续火，今天算我勤快",
    "每天一续，保命火花不能丢",
    "喂，火花快凉了，续一下",
    "续火花顺便看看你在干嘛",
    "打卡续火，咱这火可不能断",
];
pub const QM_SEED_VERSION: &str = "1.0.1";
const MESSAGE: &str = "顺手续个火花";
type Fields = Map<String, Value>;
const RUNTIME: [&str; 3] = ["appVersion", "smtpPassEnc", "smtpPassUndecryptable"];
const COPIES: [&str; 8] = [
    "smtpHost",
    "smtpPort",
    "smtpUser",
    "smtpPass",
    "smtpTo",
    "notifyOn",
    "quickMessages",
    "closeBehavior",
];

// No Debug for the global config: smtp_pass may hold a decrypted secret.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "Value")]
pub struct Config {
    pub accounts: Vec<Account>,
    pub active_account_id: String,
    pub close_behavior: String,
    pub auto_start: bool,
    pub notify_on: bool,
    pub smtp_host: String,
    pub smtp_port: String,
    pub smtp_user: String,
    pub smtp_pass: String,
    pub smtp_to: String,
    pub quick_messages: Vec<String>,
    pub qm_seed_ver: String,
    pub ui_particles: bool,
    pub disable_gpu: bool,
    pub win_bounds: Value,
    pub low_memory_mode: bool,
    #[serde(skip)]
    pub smtp_pass_enc: Option<String>,
    #[serde(skip)]
    pub smtp_pass_undecryptable: bool,
    #[serde(flatten)]
    pub extra: Fields,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub targets: Vec<Value>,
    pub message: String,
    pub time: String,
    pub friend_times: Fields,
    pub auto: bool,
    pub interval_ms: u64,
    pub skip_sent_today: bool,
    pub network_mode: String,
    pub second_time_enabled: bool,
    pub second_time: String,
    pub random_message: bool,
    pub random_interval: bool,
    pub interval_max_ms: u64,
    #[serde(flatten)]
    pub extra: Fields,
}

pub fn default_config() -> Config {
    Config {
        accounts: vec![],
        active_account_id: String::new(),
        close_behavior: "tray".into(),
        auto_start: false,
        notify_on: false,
        smtp_host: String::new(),
        smtp_port: "465".into(),
        smtp_user: String::new(),
        smtp_pass: String::new(),
        smtp_to: String::new(),
        quick_messages: PURE_TEXT_QUICK_MESSAGES
            .into_iter()
            .map(String::from)
            .collect(),
        qm_seed_ver: String::new(),
        ui_particles: false,
        disable_gpu: false,
        win_bounds: Value::Null,
        low_memory_mode: true,
        smtp_pass_enc: None,
        smtp_pass_undecryptable: false,
        extra: Fields::new(),
    }
}

pub fn account_defaults() -> Account {
    Account {
        id: String::new(),
        name: String::new(),
        targets: vec![],
        message: MESSAGE.into(),
        time: "09:00".into(),
        friend_times: Fields::new(),
        auto: false,
        interval_ms: 2000,
        skip_sent_today: false,
        network_mode: "always".into(),
        second_time_enabled: false,
        second_time: "21:00".into(),
        random_message: false,
        random_interval: false,
        interval_max_ms: 8000,
        extra: Fields::new(),
    }
}

impl Default for Config {
    fn default() -> Self {
        default_config()
    }
}
impl Default for Account {
    fn default() -> Self {
        account_defaults()
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}
fn take_str(fields: &mut Fields, key: &str, fallback: &str) -> String {
    match fields.remove(key).filter(truthy) {
        Some(Value::String(s)) => s,
        Some(v @ (Value::Number(_) | Value::Bool(_))) => v.to_string(),
        _ => fallback.to_owned(),
    }
}
fn take_bool(fields: &mut Fields, key: &str) -> bool {
    fields.remove(key).is_some_and(|v| truthy(&v))
}
fn interval(fields: &mut Fields, key: &str, default: u64) -> u64 {
    take_str(fields, key, "")
        .trim()
        .parse()
        .ok()
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

pub fn normalize_account(raw: &Value, index: usize) -> Account {
    let mut f = raw.as_object().cloned().unwrap_or_default();
    for key in COPIES.into_iter().chain(RUNTIME) {
        f.remove(key);
    }
    let mut a = account_defaults();
    a.id = take_str(&mut f, "id", "").trim().to_owned();
    if a.id.is_empty() {
        a.id = format!("acct-legacy-{}", index + 1);
    }
    a.name = take_str(&mut f, "name", "").trim().to_owned();
    if a.name.is_empty() {
        a.name = format!("账号{}", index + 1);
    }
    if let Some(Value::Array(rows)) = f.remove("targets") {
        a.targets = dedupe_targets(&rows);
    }
    a.message = take_str(&mut f, "message", MESSAGE);
    a.time = take_str(&mut f, "time", "09:00");
    if let Some(Value::Object(map)) = f.remove("friendTimes") {
        a.friend_times = map;
    }
    for target in &a.targets {
        if let Some(nick) = target["nickname"].as_str() {
            if truthy(&target["time"]) {
                let t = &target["time"];
                a.friend_times.insert(
                    norm_friend_nick(nick),
                    Value::String(
                        t.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| t.to_string()),
                    ),
                );
            }
        }
    }
    a.auto = take_bool(&mut f, "auto");
    a.interval_ms = interval(&mut f, "intervalMs", 2000);
    a.skip_sent_today = take_bool(&mut f, "skipSentToday");
    if take_str(&mut f, "networkMode", "") == "auto" {
        a.network_mode = "auto".into();
    }
    a.second_time_enabled = take_bool(&mut f, "secondTimeEnabled");
    a.second_time = take_str(&mut f, "secondTime", "21:00");
    a.random_message = take_bool(&mut f, "randomMessage");
    a.random_interval = take_bool(&mut f, "randomInterval");
    a.interval_max_ms = interval(&mut f, "intervalMaxMs", 8000);
    a.extra = f;
    a
}

impl From<Value> for Config {
    fn from(value: Value) -> Self {
        migrate_config(&value)
    }
}

pub fn migrate_config(raw: &Value) -> Config {
    let mut f = raw.as_object().cloned().unwrap_or_default();
    for key in RUNTIME {
        f.remove(key);
    }
    let mut cfg = default_config();
    cfg.accounts = match f.remove("accounts") {
        Some(Value::Array(rows)) => rows
            .iter()
            .enumerate()
            .map(|(i, v)| normalize_account(v, i))
            .collect(),
        _ if raw["targets"].is_array() || truthy(&raw["message"]) || truthy(&raw["time"]) => {
            vec![normalize_account(raw, 0)]
        }
        _ => vec![],
    };
    let active = take_str(&mut f, "activeAccountId", "");
    let selected = if active.is_empty() {
        raw["currAcct"]
            .as_u64()
            .and_then(|i| cfg.accounts.get(i as usize))
    } else {
        cfg.accounts.iter().find(|a| a.id == active)
    };
    if let Some(a) = selected.or_else(|| cfg.accounts.first()) {
        cfg.active_account_id = a.id.clone();
    }
    cfg.close_behavior = take_str(&mut f, "closeBehavior", "tray");
    cfg.auto_start = take_bool(&mut f, "autoStart");
    cfg.notify_on = take_bool(&mut f, "notifyOn");
    cfg.smtp_host = take_str(&mut f, "smtpHost", "");
    cfg.smtp_port = take_str(&mut f, "smtpPort", "465");
    cfg.smtp_user = take_str(&mut f, "smtpUser", "");
    cfg.smtp_pass = take_str(&mut f, "smtpPass", "");
    cfg.smtp_to = take_str(&mut f, "smtpTo", "");
    cfg.ui_particles = take_bool(&mut f, "uiParticles");
    cfg.disable_gpu = take_bool(&mut f, "disableGpu");
    cfg.low_memory_mode = f
        .remove("lowMemoryMode")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.win_bounds = f
        .remove("winBounds")
        .filter(Value::is_object)
        .unwrap_or_default();
    if let Some(Value::Array(messages)) = f.remove("quickMessages") {
        let strings: Vec<_> = messages
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        if !strings.is_empty() {
            cfg.quick_messages = strings;
        }
    }
    if f.remove("qmSeedVer").as_ref().and_then(Value::as_str) != Some(QM_SEED_VERSION) {
        for msg in PURE_TEXT_QUICK_MESSAGES {
            if !cfg.quick_messages.iter().any(|s| s == msg) {
                cfg.quick_messages.push(msg.into());
            }
        }
    }
    cfg.qm_seed_ver = QM_SEED_VERSION.into();
    cfg.extra = f;
    cfg
}

/// The temporary file and destination share a directory (and a volume).
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static WRITE: Mutex<()> = Mutex::new(());
    let _guard = WRITE.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    let tmp = PathBuf::from(name);
    // Don't follow an old .tmp symlink or truncate a hard link.
    if let Err(e) = fs::remove_file(&tmp) {
        if e.kind() != io::ErrorKind::NotFound {
            return Err(e);
        }
    }
    let mut file = fs::File::create_new(&tmp)?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| {
        // SAFETY: both NUL-terminated path buffers live through MoveFileExW.
        unsafe {
            MoveFileExW(
                &HSTRING::from(tmp.as_path()),
                &HSTRING::from(path),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        }
        .map_err(io::Error::other)
    });
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn dpapi(input: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    let blob = CRYPT_INTEGER_BLOB {
        cbData: input
            .len()
            .try_into()
            .map_err(|_| io::Error::other("DPAPI 输入过长"))?,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: DPAPI borrows the input for this call and allocates the output with
    // LocalAlloc. No description is requested. Copy the bytes before LocalFree.
    unsafe {
        let flags = CRYPTPROTECT_UI_FORBIDDEN;
        if protect {
            CryptProtectData(&blob, PCWSTR::null(), None, None, None, flags, &mut out)
        } else {
            CryptUnprotectData(&blob, None, None, None, None, flags, &mut out)
        }
        .map_err(io::Error::other)?;
        if out.pbData.is_null() {
            return Err(io::Error::other("DPAPI 未返回数据"));
        }
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        if !protect {
            for i in 0..bytes.len() {
                out.pbData.add(i).write_volatile(0);
            }
        }
        let _ = LocalFree(Some(HLOCAL(out.pbData.cast())));
        Ok(bytes)
    }
}

pub fn load_config(data_dir: &Path) -> Config {
    let mut cfg: Config = read_json(&data_dir.join("config.json")).unwrap_or_default();
    let raw = &cfg.smtp_pass;
    if raw.starts_with("enc:") || raw.starts_with("dpapi:") {
        let plain = raw
            .strip_prefix("dpapi:")
            .and_then(|b| STANDARD.decode(b).ok())
            .filter(|b| !b.is_empty())
            .and_then(|b| dpapi(&b, false).ok())
            .and_then(|b| String::from_utf8(b).ok())
            .filter(|s| !s.is_empty());
        if let Some(s) = plain {
            cfg.smtp_pass = s;
        } else {
            cfg.smtp_pass_enc = Some(std::mem::take(&mut cfg.smtp_pass));
            cfg.smtp_pass_undecryptable = true;
        }
    }
    cfg
}

pub fn save_config(data_dir: &Path, cfg: &Config) -> io::Result<()> {
    let mut disk = migrate_config(&serde_json::to_value(cfg)?);
    disk.smtp_pass = if !cfg.smtp_pass.is_empty() {
        // Never fall back to writing a plaintext password if DPAPI is unavailable.
        format!(
            "dpapi:{}",
            STANDARD.encode(dpapi(cfg.smtp_pass.as_bytes(), true)?)
        )
    } else if cfg.smtp_pass_undecryptable {
        cfg.smtp_pass_enc
            .clone()
            .filter(|s| s.starts_with("enc:") || s.starts_with("dpapi:"))
            .ok_or_else(|| io::Error::other("无法回填原始 SMTP 密文"))?
    } else {
        String::new()
    };
    atomic_write(
        &data_dir.join("config.json"),
        &serde_json::to_vec_pretty(&disk)?,
    )
}

#[cfg(test)]
mod tests;
