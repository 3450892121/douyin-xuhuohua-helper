use super::{config::atomic_write, read_json};
use regex::Regex;
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

pub const BRIDGE_MAX_ARG_LEN: usize = 65536;
pub const FRIEND_LIST_MAX_ROWS: usize = 500;
static ICON_AVATAR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i-u)flame|fire|spark|huohua|emoji|gray_normal|lit_normal|/icons?/|_icon\b|icon[_-]",
    )
    .unwrap()
});
static PAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https?://(?:[^/?#]+\.)?douyin\.com(?:/(?:chat|messages|jingxuan)(?:/|$)|/?$)")
        .unwrap()
});
static CDN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?i-u:[a-z][a-z0-9+.\-]*)://[^/]+").unwrap());
static PRESENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:在线|[0-9]+\s*(?:分钟|小时|天|周|个月|月)内在线)$").unwrap());

fn field<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}
// The live bridge accepts strings. Older JSON caches can carry numeric IDs:
// keep their decimal representation without rounding through f64.
fn row_id(row: &Value) -> Cow<'_, str> {
    match &row["id"] {
        Value::Number(n) => Cow::Owned(n.to_string()),
        Value::String(s) => Cow::Borrowed(s.trim()),
        _ => Cow::Borrowed(""),
    }
}
fn text(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
pub fn norm_friend_nick(s: &str) -> String {
    text(&s.replace(
        [
            '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{feff}',
        ],
        "",
    ))
}
fn unsigned(s: &str) -> &str {
    s.split(['?', '#']).next().unwrap_or_default()
}
pub fn norm_friend_avatar(s: &str) -> &str {
    let s = unsigned(s.trim());
    if s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("data:"))
        || ICON_AVATAR_RE.is_match(s)
        || PAGE.is_match(s)
    {
        ""
    } else {
        s
    }
}
pub fn is_default_avatar_url(s: &str) -> bool {
    unsigned(s)
        .to_ascii_lowercase()
        .contains("/aweme_default_avatar.")
}
pub fn friend_avatar_key(s: &str) -> &str {
    let s = norm_friend_avatar(s);
    if is_default_avatar_url(s) {
        return "";
    }
    CDN.find(s).map_or(s, |m| &s[m.end()..])
}
pub fn is_presence_text(s: &str) -> bool {
    PRESENCE.is_match(&text(s))
}

pub fn friend_fingerprints(row: &Value) -> Vec<String> {
    let mut keys = vec![];
    let id = text(&row_id(row));
    if !id.is_empty() {
        keys.push(format!("id:{id}"));
    }
    let nick = norm_friend_nick(field(row, "nickname"));
    let key = friend_avatar_key(field(row, "avatarUrl"));
    if !nick.is_empty() && !key.is_empty() {
        keys.push(format!("na:{nick}|{key}"));
    }
    keys
}

// As in main.js a default portrait is a loaded image, not a missing snapshot.
// It never supplies an avatar key, and can't justify a nickname-only send.
pub fn friend_has_identity(row: &Value) -> bool {
    !row_id(row).is_empty() || !norm_friend_avatar(field(row, "avatarUrl")).is_empty()
}
fn conflict(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && a != b
}

// Precompute comparison fields once per snapshot, not once per pair of rows.
struct Snapshot {
    nick: String,
    id: String,
    avatar: String,
    identified: bool,
    message: String,
    time: String,
}
impl Snapshot {
    fn new(row: &Value) -> Self {
        Self {
            nick: norm_friend_nick(field(row, "nickname")),
            id: text(&row_id(row)),
            avatar: friend_avatar_key(field(row, "avatarUrl")).into(),
            identified: friend_has_identity(row),
            message: text(field(row, "lastMessage")),
            time: text(field(row, "lastTimeText")),
        }
    }
    fn strong(&self, other: &Self) -> bool {
        if !self.id.is_empty() && !other.id.is_empty() {
            return self.id == other.id;
        }
        !self.avatar.is_empty() && self.avatar == other.avatar && self.nick == other.nick
    }
    fn weak(&self, other: &Self) -> bool {
        !self.nick.is_empty()
            && self.nick == other.nick
            && !conflict(&self.id, &other.id)
            && !conflict(&self.avatar, &other.avatar)
            && (self.identified != other.identified
                || (!conflict(&self.message, &other.message) && !conflict(&self.time, &other.time)))
    }
}
pub fn friends_weak_same(a: &Value, b: &Value) -> bool {
    Snapshot::new(a).weak(&Snapshot::new(b))
}

pub fn merge_friend_rows(dst: &mut Value, src: &Value) {
    if !dst.is_object() {
        return;
    }
    if row_id(dst).is_empty() && !row_id(src).is_empty() {
        dst["id"] = src["id"].clone();
    }
    for k in ["lastMessage", "lastTimeText"] {
        let old = field(dst, k);
        let new = field(src, k);
        if !new.trim().is_empty()
            && (old.trim().is_empty()
                || (k == "lastMessage" && is_presence_text(old) && !is_presence_text(new)))
        {
            dst[k] = src[k].clone();
        }
    }
    if norm_friend_avatar(field(dst, "avatarUrl")).is_empty()
        && !norm_friend_avatar(field(src, "avatarUrl")).is_empty()
    {
        dst["avatarUrl"] = src["avatarUrl"].clone();
    }
    for k in ["hasSpark", "unread"] {
        if src[k] == true {
            dst[k] = Value::Bool(true);
        }
    }
}

pub fn dedupe_friends(rows: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = vec![];
    let mut keys: Vec<Snapshot> = vec![];
    for row in rows {
        let key = Snapshot::new(row);
        if key.nick.is_empty() {
            continue;
        }
        let hit = keys
            .iter()
            .position(|k| key.strong(k))
            .or_else(|| keys.iter().position(|k| key.weak(k)));
        if let Some(i) = hit {
            merge_friend_rows(&mut out[i], row);
            keys[i] = Snapshot::new(&out[i]);
        } else {
            keys.push(key);
            let mut first = row.clone();
            first["domIndex"] = json!(out.len());
            out.push(first);
        }
    }
    out
}

pub(crate) fn target_nick(t: &Value) -> &str {
    t.as_str().unwrap_or_else(|| field(t, "nickname"))
}
pub fn dedupe_targets(targets: &[Value]) -> Vec<Value> {
    let mut seen = HashSet::new();
    targets
        .iter()
        .filter(|t| {
            let nick = norm_friend_nick(target_nick(t));
            !nick.is_empty() && seen.insert(nick)
        })
        .cloned()
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub id: String,
    pub ambiguous: bool,
    pub reason: String,
}

pub fn resolve_send_target_id(nickname: &str, friends: &[Value]) -> ResolvedTarget {
    let nick = norm_friend_nick(nickname);
    let mut ids = HashSet::new();
    let mut avatars = HashSet::new();
    let mut placeholder = false;
    let mut count = 0;
    for row in friends
        .iter()
        .filter(|r| norm_friend_nick(field(r, "nickname")) == nick)
    {
        count += 1;
        let id = row_id(row);
        if !id.is_empty() {
            ids.insert(id);
        }
        let url = field(row, "avatarUrl");
        placeholder |= is_default_avatar_url(url);
        let key = friend_avatar_key(url);
        if !key.is_empty() {
            avatars.insert(key);
        }
    }
    let reason = if nick.is_empty() || nick.encode_utf16().count() > 200 {
        "请填写有效昵称"
    } else if ids.len() > 1 {
        "同名好友存在多个会话 ID"
    } else if avatars.len() > 1 {
        "同名好友存在不同头像"
    } else if count > 1 && ids.is_empty() && placeholder {
        "同名好友含默认占位头像"
    } else if count > 1 && ids.is_empty() && avatars.is_empty() {
        "同名好友缺少可区分的身份信息"
    } else {
        ""
    };
    let ambiguous = !reason.is_empty();
    let id = if ambiguous {
        String::new()
    } else {
        ids.into_iter().next().unwrap_or_default().into_owned()
    };
    ResolvedTarget {
        id,
        ambiguous,
        reason: reason.into(),
    }
}

#[derive(Debug)]
pub struct GuardedList {
    /// Empty means keep the previous in-memory/UI/disk snapshot.
    pub friends: Vec<Value>,
    pub warn: Option<String>,
    pub payload_truncated: bool,
    pub rows_truncated: bool,
}

pub fn guard_friend_list(rows: &[Value], raw_payload: Option<&str>) -> GuardedList {
    let mut friends = dedupe_friends(rows);
    let n = friends.len();
    let rows_truncated = n > FRIEND_LIST_MAX_ROWS;
    let mut payload_truncated = false;
    let warn = if rows_truncated {
        friends.truncate(FRIEND_LIST_MAX_ROWS);
        Some(format!(
            "解析结果 {n} 条，超过上限，已截断保留前 {FRIEND_LIST_MAX_ROWS} 条"
        ))
    } else if n == 0 {
        let len = raw_payload.map_or(-1, |s| s.encode_utf16().count() as isize);
        payload_truncated = len == BRIDGE_MAX_ARG_LEN as isize;
        let hint = if payload_truncated {
            "，达到桥接上限，疑似被截断"
        } else {
            ""
        };
        Some(format!(
            "解析结果为空，保留原有列表不覆盖（原始载荷长度 {len}{hint}）"
        ))
    } else {
        None
    };
    GuardedList {
        friends,
        warn,
        payload_truncated,
        rows_truncated,
    }
}

fn cache_file(dir: &Path, account_id: &str) -> io::Result<PathBuf> {
    if account_id.trim().is_empty() || account_id.contains(['/', '\\', ':', '\0']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "无效账号 ID"));
    }
    Ok(dir.join(format!("friends-{account_id}.json")))
}
pub fn load_cached_friends(data_dir: &Path, account_id: &str) -> Vec<Value> {
    let Ok(path) = cache_file(data_dir, account_id) else {
        return vec![];
    };
    let raw: Vec<Value> = read_json(&path).unwrap_or_default();
    let clean = guard_friend_list(&raw, None).friends;
    if !clean.is_empty() && clean != raw {
        // Repair is best effort. Even on read-only media return the deduplicated list.
        if let Ok(bytes) = serde_json::to_vec(&clean) {
            let _ = atomic_write(&path, &bytes);
        }
    }
    clean
}
pub fn save_cached_friends(data_dir: &Path, account_id: &str, rows: &[Value]) -> io::Result<()> {
    let path = cache_file(data_dir, account_id)?;
    let clean = guard_friend_list(rows, None).friends;
    if !clean.is_empty() {
        atomic_write(&path, &serde_json::to_vec(&clean)?)?;
    }
    Ok(())
}
pub fn clear_cached_friends(data_dir: &Path, account_id: &str) -> io::Result<()> {
    match fs::remove_file(cache_file(data_dir, account_id)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

#[cfg(test)]
mod tests;
