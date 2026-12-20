use super::{
    config::{atomic_write, Account},
    friends::{norm_friend_nick, target_nick},
};
use chrono::NaiveDateTime;
use serde::Serialize;
use serde_json::Value;
use std::{
    io,
    path::{Path, PathBuf},
};

pub fn resolve_friend_time(acct: &Account, target: &Value) -> Option<String> {
    let nick = target_nick(target);
    if nick.is_empty() {
        return None;
    }
    let valid = |v: &Value| v.as_str().filter(|t| !t.is_empty()).map(str::to_owned);
    if let Some(t) = valid(&target["time"]).or_else(|| acct.friend_times.get(nick).and_then(valid))
    {
        return Some(t);
    }
    let key = norm_friend_nick(nick);
    acct.friend_times.iter().find_map(|(k, v)| {
        if norm_friend_nick(k) == key {
            valid(v)
        } else {
            None
        }
    })
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ScheduledFriend {
    pub nick: String,
    pub time: String,
}
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FriendSchedule {
    pub friends: Vec<ScheduledFriend>,
    pub global_nicks: Vec<String>,
}
pub fn build_friend_schedule(acct: &Account) -> FriendSchedule {
    let mut plan = FriendSchedule::default();
    for target in &acct.targets {
        let nick = target_nick(target);
        if nick.is_empty() {
            continue;
        }
        if let Some(time) = resolve_friend_time(acct, target) {
            plan.friends.push(ScheduledFriend {
                nick: nick.into(),
                time,
            });
        } else {
            plan.global_nicks.push(nick.into());
        }
    }
    plan
}

pub fn hhmm_to_minutes(s: &str) -> i64 {
    let mut parts = s
        .trim()
        .split(':')
        .map(|p| p.trim().parse::<i32>().map(i64::from).unwrap_or(0));
    parts.next().unwrap_or(0) * 60 + parts.next().unwrap_or(0)
}

// Local wall time. At the exact minute the next occurrence is tomorrow.
pub fn next_time(hhmm: &str, now: NaiveDateTime) -> NaiveDateTime {
    let mut parts = hhmm.split(':').map(|s| match s.trim() {
        "" => Some(0),
        s => s.parse::<u32>().ok(),
    });
    let h = parts.next().flatten().filter(|v| *v < 24).unwrap_or(9);
    let m = parts.next().flatten().filter(|v| *v < 60).unwrap_or(0);
    let target = now.date().and_hms_opt(h, m, 0).expect("validated time");
    if target <= now {
        target + chrono::Days::new(1)
    } else {
        target
    }
}

pub const SECOND_SLOT_WRAP_WINDOW_MIN: i64 = 360;
#[derive(Debug)]
pub struct SlotItem {
    pub label: String,
    pub time: String,
}
pub fn second_slot_order_conflicts(second_time: &str, items: &[SlotItem]) -> Vec<String> {
    let s = hhmm_to_minutes(second_time);
    items
        .iter()
        .filter(|it| {
            let m = hhmm_to_minutes(&it.time);
            m > s || (m < s && 1440 - s + m < SECOND_SLOT_WRAP_WINDOW_MIN)
        })
        .map(|it| it.label.clone())
        .collect()
}

#[derive(Debug, Serialize)]
pub struct TaskBat {
    pub path: PathBuf,
    pub content: String,
    pub create: String,
    pub delete: String,
}

fn task_time(s: &str) -> io::Result<String> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "时间格式须为 HH:MM（24 小时制，如 09:30）",
        )
    };
    let (h, m) = s.split_once(':').ok_or_else(invalid)?;
    if !(1..=2).contains(&h.len())
        || m.len() != 2
        || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let hour = h.parse::<u8>().map_err(|_| invalid())?;
    let minute = m.parse::<u8>().map_err(|_| invalid())?;
    if hour > 23 || minute > 59 {
        return Err(invalid());
    }
    Ok(format!("{hour:02}:{minute:02}"))
}

/// Generate only. Neither schtasks nor cmd is started by this function.
pub fn generate_schtasks_bat(
    exe_path: &str,
    time_str: &str,
    data_dir: &Path,
) -> io::Result<TaskBat> {
    let time = task_time(time_str)?;
    // The nested /TR quotes can expose cmd metacharacters. Reject them even in the path.
    if exe_path.trim().is_empty()
        || exe_path.chars().any(char::is_control)
        || exe_path.contains(['"', '%', '!', '^', '&', '|', '<', '>'])
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "计划任务程序路径无效",
        ));
    }
    let create = format!(
        r#"schtasks /Create /TN "DY-XH-Auto-Spark" /TR "\"{exe_path}\" --auto" /SC DAILY /ST {time} /F"#
    );
    let delete = r#"schtasks /Delete /TN "DY-XH-Auto-Spark" /F"#.to_owned();
    let content=[
        "@echo off","chcp 65001 >nul","echo =====================",
        "echo  抖音自动续火花 - 计划任务",
        &format!("echo  每天 {time} 自动执行一次（全部账号各自已选好友一起发送，各账号的独立时间仅应用常驻时生效）"),
        "echo =====================",&create,"if errorlevel 1 exit /b 1","echo.",
        "echo 已创建或更新。删除任务用下面的命令",&format!("echo {delete}"),"pause",
    ].join("\r\n");
    let path = data_dir.join("install-task.bat");
    atomic_write(&path, content.as_bytes())?;
    Ok(TaskBat {
        path,
        content,
        create,
        delete,
    })
}

pub const RUN_VALUE_NAME: &str = "douyin-xuhuohua-helper";
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub fn format_autostart_command(exe_path: &str) -> String {
    format!("\"{exe_path}\" --hidden")
}

fn normalized_path(path: &str) -> String {
    path.trim()
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\\")
        .to_lowercase()
}
fn split_command(value: &str) -> (&str, &str) {
    let line = value.trim();
    if let Some(quoted) = line.strip_prefix('"') {
        quoted
            .split_once('"')
            .map_or(("", ""), |(p, args)| (p, args.trim()))
    } else {
        line.split_once(char::is_whitespace)
            .map_or((line, ""), |(p, args)| (p, args.trim()))
    }
}

/// Only clean our own packaged app. The shared Electron value may belong to another product.
pub fn is_stale_run_entry(name: &str, value: &str, current_exe: &str) -> bool {
    let current = normalized_path(current_exe);
    if current.rsplit('\\').next() != Some("xhhelper.exe") {
        return false;
    }
    let path = normalized_path(split_command(value).0);
    let same = path == current;
    let canonical = name.eq_ignore_ascii_case(RUN_VALUE_NAME);
    if canonical && same {
        return false;
    }
    let shared = name.eq_ignore_ascii_case("electron.app.Electron");
    let legacy = name.eq_ignore_ascii_case("electron.app.douyin-xuhuohua-helper");
    let packaged = path.rsplit('\\').next() == Some("xhhelper.exe");
    let ours = path.contains("抖音续火花助手");
    if shared {
        return same || ours;
    }
    (legacy && (ours || packaged)) || (packaged && !same && (ours || canonical))
}

pub trait RunRegistry {
    fn entries(&self) -> io::Result<Vec<(String, String)>>;
    fn set(&mut self, name: &str, command: &str) -> io::Result<()>;
    fn remove(&mut self, name: &str) -> io::Result<()>;
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStartSetting {
    pub open_at_login: bool,
    pub exec_path: String,
    pub app_path: String,
}

pub fn get_auto_start_setting(
    registry: &impl RunRegistry,
    current_exe: &str,
) -> io::Result<AutoStartSetting> {
    let cmd = registry
        .entries()?
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(RUN_VALUE_NAME))
        .map(|(_, v)| v)
        .unwrap_or_default();
    let (exe, args) = split_command(&cmd);
    Ok(AutoStartSetting {
        open_at_login: !exe.is_empty()
            && normalized_path(exe) == normalized_path(current_exe)
            && args == "--hidden",
        exec_path: exe.into(),
        app_path: current_exe.into(),
    })
}
pub fn apply_auto_start(
    registry: &mut impl RunRegistry,
    current_exe: &str,
    enabled: bool,
) -> io::Result<()> {
    if current_exe.trim().is_empty() || current_exe.contains(['"', '\r', '\n', '\0']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "无效启动路径"));
    }
    for (name, value) in registry.entries()? {
        if !name.eq_ignore_ascii_case(RUN_VALUE_NAME)
            && is_stale_run_entry(&name, &value, current_exe)
        {
            registry.remove(&name)?;
        }
    }
    if enabled {
        registry.set(RUN_VALUE_NAME, &format_autostart_command(current_exe))
    } else {
        registry.remove(RUN_VALUE_NAME)
    }
}

#[cfg(not(test))]
pub struct WindowsRunRegistry;

#[cfg(not(test))]
impl RunRegistry for WindowsRunRegistry {
    fn entries(&self) -> io::Result<Vec<(String, String)>> {
        use winreg::{enums::REG_SZ, types::FromRegValue, HKCU};
        let key = match HKCU.open_subkey(RUN_KEY) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            result => result?,
        };
        let mut result = vec![];
        for entry in key.enum_values() {
            let (name, value) = entry?;
            if value.vtype == REG_SZ {
                result.push((name, String::from_reg_value(&value)?));
            }
        }
        Ok(result)
    }
    fn set(&mut self, name: &str, command: &str) -> io::Result<()> {
        let (key, _) = winreg::HKCU.create_subkey(RUN_KEY)?;
        key.set_value(name, &command)
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        use winreg::{enums::KEY_SET_VALUE, HKCU};
        let result = HKCU
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .and_then(|key| key.delete_value(name));
        match result {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
}

#[cfg(test)]
mod tests;
