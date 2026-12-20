use super::{config::atomic_write, friends::norm_friend_nick, read_json};
use chrono::{DateTime, Local, NaiveDate, SecondsFormat, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    io,
    path::{Path, PathBuf},
};

pub fn today_str() -> String {
    date_str(Local::now().date_naive())
}
pub fn date_str(day: NaiveDate) -> String {
    day.format("%Y-%m-%d").to_string()
}

pub type SendLog = BTreeMap<String, BTreeMap<String, String>>;
pub struct SendLogStore {
    file: PathBuf,
    log: SendLog,
}

impl SendLogStore {
    pub fn new(data_dir: &Path) -> Self {
        let file = data_dir.join("send-log.json");
        Self {
            log: read_json(&file).unwrap_or_default(),
            file,
        }
    }
    pub fn load_send_log(&self) -> &SendLog {
        &self.log
    }

    pub fn with_sent_today(&self, account_id: &str, list: &[Value]) -> Vec<Value> {
        self.with_sent_on(account_id, list, Local::now().date_naive())
    }
    pub fn with_sent_on(&self, account_id: &str, list: &[Value], day: NaiveDate) -> Vec<Value> {
        let day = date_str(day);
        let sent: HashSet<_> = self
            .log
            .get(account_id)
            .into_iter()
            .flatten()
            .filter(|(_, date)| **date == day)
            .map(|(nick, _)| norm_friend_nick(nick))
            .collect();
        list.iter()
            .map(|row| {
                let mut copy = if row.is_object() {
                    row.clone()
                } else {
                    json!({})
                };
                let nick = norm_friend_nick(row["nickname"].as_str().unwrap_or_default());
                copy["sentToday"] = json!(!nick.is_empty() && sent.contains(&nick));
                copy
            })
            .collect()
    }

    pub fn was_sent_today(&self, account_id: &str, nick: &str) -> bool {
        self.was_sent_on(account_id, nick, Local::now().date_naive())
    }
    pub fn was_sent_on(&self, account_id: &str, nick: &str, day: NaiveDate) -> bool {
        let key = norm_friend_nick(nick);
        let day = date_str(day);
        !key.is_empty()
            && self.log.get(account_id).is_some_and(|log| {
                log.iter()
                    .any(|(old, date)| *date == day && norm_friend_nick(old) == key)
            })
    }

    pub fn mark_sent(&mut self, account_id: &str, nick: &str) -> io::Result<()> {
        self.mark_sent_on(account_id, nick, Local::now().date_naive())
    }
    pub fn mark_sent_on(&mut self, account_id: &str, nick: &str, day: NaiveDate) -> io::Result<()> {
        let log = self.log.entry(account_id.into()).or_default();
        let key = norm_friend_nick(nick);
        let key = if key.is_empty() { nick.to_owned() } else { key };
        log.retain(|old, _| norm_friend_nick(old) != key);
        log.insert(key, date_str(day));
        // Keep the successful send in memory even on I/O failure, to prevent a retry.
        atomic_write(&self.file, &serde_json::to_vec_pretty(&self.log)?)
    }

    pub fn remove_send_log_account(&mut self, account_id: &str) -> io::Result<()> {
        if self.log.remove(account_id).is_some() {
            atomic_write(&self.file, &serde_json::to_vec_pretty(&self.log)?)?;
        }
        Ok(())
    }
}

pub fn count_sent_friends(rows: &[Value]) -> usize {
    rows.iter()
        .filter(|r| r["sentToday"] == true)
        .filter_map(|r| r["nickname"].as_str())
        .map(norm_friend_nick)
        .filter(|k| !k.is_empty())
        .collect::<HashSet<_>>()
        .len()
}

#[derive(Debug, Default, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct SendCounts {
    pub ok: i64,
    pub fail: i64,
    pub total: i64,
    pub skipped: i64,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct HistoryEntry {
    #[serde(flatten)]
    pub counts: SendCounts,
    pub status: String,
    pub at: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}
pub type Calendar = BTreeMap<String, HistoryEntry>;
pub type SendHistory = BTreeMap<String, Calendar>;
pub struct SendHistoryStore {
    file: PathBuf,
    history: SendHistory,
}
impl SendHistoryStore {
    pub fn new(data_dir: &Path) -> Self {
        let file = data_dir.join("send-history.json");
        Self {
            history: read_json(&file).unwrap_or_default(),
            file,
        }
    }
    pub fn load_send_history(&self) -> &SendHistory {
        &self.history
    }
    pub fn get_send_history(&self, account_id: &str) -> Calendar {
        self.history.get(account_id).cloned().unwrap_or_default()
    }
    pub fn record_send_history(&mut self, account_id: &str, counts: SendCounts) -> io::Result<()> {
        self.record_send_history_at(account_id, counts, Local::now())
    }
    pub fn record_send_history_at<T: TimeZone>(
        &mut self,
        account_id: &str,
        counts: SendCounts,
        now: DateTime<T>,
    ) -> io::Result<()> {
        if counts.total <= 0 || (counts.ok <= 0 && counts.fail <= 0 && counts.skipped <= 0) {
            return Ok(());
        }
        let day = date_str(now.date_naive());
        let at = now.to_utc().to_rfc3339_opts(SecondsFormat::Millis, true);
        let prev = self
            .history
            .entry(account_id.into())
            .or_default()
            .entry(day)
            .or_default();
        if prev.counts.ok > 0 && counts.ok <= 0 && counts.fail <= 0 {
            prev.counts.skipped = prev.counts.skipped.max(counts.skipped);
            prev.at = at;
        } else {
            let status = if counts.fail > 0 { "fail" } else { "ok" }.into();
            *prev = HistoryEntry {
                counts,
                status,
                at,
                ..Default::default()
            };
        }
        atomic_write(&self.file, &serde_json::to_vec_pretty(&self.history)?)
    }
    pub fn clear_send_history(&mut self, account_id: &str) -> io::Result<()> {
        if self.history.remove(account_id).is_some() {
            atomic_write(&self.file, &serde_json::to_vec_pretty(&self.history)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
