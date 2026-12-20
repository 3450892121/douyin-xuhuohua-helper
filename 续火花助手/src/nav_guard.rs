use serde::Deserialize;
use serde_json::Value;
use std::time::{Duration, Instant};
use url::Url;

pub const NAV_ALLOW_HOSTS: [&str; 10] = [
    "douyin.com",
    "douyinvod.com",
    "byteimg.com",
    "amemv.com",
    "douyinpic.com",
    "zjcdn.com",
    "snssdk.com",
    "bytedance.com",
    "bytedance.net",
    "yhgfb-cn-static.com",
];
pub use douyin_xuhuohua_helper::core::friends::BRIDGE_MAX_ARG_LEN;

fn under(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|s| s.ends_with('.'))
}

pub fn is_local_frame_document(url: &str) -> bool {
    let url = url.trim();
    url.eq_ignore_ascii_case("about:blank") || url.eq_ignore_ascii_case("about:srcdoc")
}

fn is_web_url(url: &str) -> bool {
    ["http://", "https://"].iter().any(|p| {
        url.get(..p.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(p))
    })
}

pub fn should_block_frame_navigation(url: &str) -> bool {
    !is_local_frame_document(url) && !is_web_url(url)
}

pub fn is_allowed_navigation_url(url: &str) -> bool {
    is_web_url(url)
        && Url::parse(url).is_ok_and(|u| {
            u.host_str()
                .is_some_and(|h| NAV_ALLOW_HOSTS.iter().any(|d| under(h, d)))
        })
}

pub fn is_douyin_host(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| {
        u.host_str()
            .is_some_and(|host| under(&host.to_ascii_lowercase(), "douyin.com"))
    })
}

pub fn trusted_source(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        && is_douyin_host(url)
}

// JS String.length counts UTF-16 code units. The aggregate limit uses UTF-8 bytes.
fn fits(s: &str, limit: usize) -> bool {
    s.encode_utf16().nth(limit).is_none()
}

fn valid_row(row: &Value) -> bool {
    let Some(fields) = row.as_object() else {
        return false;
    };
    row["nickname"].as_str().is_some_and(|s| fits(s, 200))
        && fields.iter().all(|(key, value)| match key.as_str() {
            "id" | "nickname" | "avatarUrl" | "lastMessage" | "lastTimeText" => {
                value.as_str().is_some_and(|s| fits(s, 2048))
            }
            "hasSpark" | "unread" => value.is_boolean(),
            "domIndex" => value.is_number(),
            _ => false,
        })
}

pub fn valid_bridge_payload(name: &str, args: &[Value]) -> bool {
    use Value::{Bool as B, Number as N, String as S};
    if args.len() > 20
        || args
            .iter()
            .filter_map(Value::as_str)
            .map(str::len)
            .sum::<usize>()
            > 256 * 1024
        || args
            .iter()
            .filter_map(Value::as_str)
            .any(|s| !fits(s, BRIDGE_MAX_ARG_LEN))
    {
        return false;
    }
    match (name, args) {
        ("qr" | "pageReady" | "error" | "log", [S(_), S(_)]) => true,
        ("qrFailed" | "chatData" | "chatDataAppend" | "chatDataSupplement", [S(_)]) => true,
        ("loginState", [B(_)]) => true,
        ("enterChat" | "sendResult", [B(_), S(_), S(_)]) => true,
        ("sendResult2", [B(_), S(_), S(_), B(_)]) => true,
        ("backList", [B(_), S(_)]) => true,
        ("progress", [N(_), N(_), S(_), S(_)]) => true,
        ("friendList", [S(json)]) => {
            serde_json::from_str::<Vec<Value>>(json).is_ok_and(|rows| rows.iter().all(valid_row))
        }
        _ => false,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub name: String,
    pub args: Vec<Value>,
}

impl Message {
    pub fn parse(source: &str, raw: &str) -> Option<Self> {
        // Even two fully escaped strings fit. Bound input before allocating JSON trees.
        if !trusted_source(source) || raw.len() > 1024 * 1024 {
            return None;
        }
        let mut msg: Self = serde_json::from_str(raw).ok()?;
        // A response to an explicit request has its own UUID and the 1 MiB envelope limit.
        // Ordinary AndroidBridge messages retain the original 65536 UTF-16 argument bound.
        if msg.name == "parseResult" {
            let [Value::String(payload), Value::String(key)] = msg.args.as_mut_slice() else {
                return None;
            };
            uuid::Uuid::parse_str(key).ok()?;
            if !serde_json::from_str::<Vec<Value>>(payload)
                .is_ok_and(|r| r.len() <= 4096 && r.iter().all(valid_row))
            {
                *payload = " ".repeat(payload.encode_utf16().count());
            }
            return Some(msg);
        }
        // Report a damaged or truncated list as an empty read, never as a successful snapshot.
        // Preserve the original UTF-16 length for guard_friend_list without passing bad data through.
        if msg.name == "friendList" {
            if let [Value::String(payload)] = msg.args.as_mut_slice() {
                if !fits(payload, BRIDGE_MAX_ARG_LEN)
                    || serde_json::from_str::<Vec<Value>>(payload).is_err()
                {
                    *payload = " ".repeat(payload.encode_utf16().take(BRIDGE_MAX_ARG_LEN).count());
                    return Some(msg);
                }
            }
        }
        valid_bridge_payload(&msg.name, &msg.args).then_some(msg)
    }
}

#[derive(Default)]
pub struct Rate {
    start: Option<Instant>,
    count: usize,
    bytes: usize,
}

impl Rate {
    pub fn accepts(&mut self, args: &[Value]) -> bool {
        if self
            .start
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            *self = Self {
                start: Some(Instant::now()),
                ..Default::default()
            };
        }
        self.count += 1;
        self.bytes += args
            .iter()
            .map(|v| v.as_str().map_or(8, str::len))
            .sum::<usize>();
        self.count <= 200 && self.bytes <= 1024 * 1024
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn all_domains_and_subdomains() {
        for d in NAV_ALLOW_HOSTS {
            for url in [
                format!("http://{d}"),
                format!("HTTPS://A.B.{d}:443/chat?x=1"),
            ] {
                assert!(is_allowed_navigation_url(&url));
                assert_eq!(is_douyin_host(&url), d == "douyin.com");
                assert!(!should_block_frame_navigation(&url));
            }
            for url in [
                format!("https://evil-{d}"),
                format!("https://{d}.example.com"),
                format!("https://{d}@evil.test"),
            ] {
                assert!(!is_allowed_navigation_url(&url));
                assert!(!is_douyin_host(&url));
                assert!(!should_block_frame_navigation(&url));
            }
        }
    }
    #[test]
    fn protocols_and_frame_exception() {
        for u in [
            "",
            "bytedance://douyin.com",
            "javascript:alert(1)",
            "file:///chat",
            "data:text/html,x",
            "bitbrowser://open",
            "about:srcdoc#x",
            "about:srcdoc?x",
            "about:srcdocument",
            "about:blank/other",
            "https:douyin.com",
            "//douyin.com",
            " https://douyin.com",
        ] {
            assert!(should_block_frame_navigation(u));
            assert!(!is_allowed_navigation_url(u));
            assert!(!trusted_source(u));
        }
        for u in [
            "about:blank",
            "  ABOUT:Blank\t",
            "about:srcdoc",
            "\n AbOuT:SrcDoc  ",
        ] {
            assert!(is_local_frame_document(u));
            assert!(!should_block_frame_navigation(u));
            assert!(!is_allowed_navigation_url(u));
            assert!(!trusted_source(u));
        }
        for url in ["https://new.captcha.invalid/a", "HTTP://vendor.test"] {
            assert!(!should_block_frame_navigation(url));
            assert!(!is_allowed_navigation_url(url));
        }
        assert!(!is_allowed_navigation_url("https://[x]"));
        assert!(!trusted_source("http://douyin.com"));
        assert!(trusted_source("https://DOUYIN.COM/chat"));
    }
    #[test]
    fn all_signatures_exact_arity_and_types() {
        for (name, args) in [
            ("qr", json!(["", ""])),
            ("qrFailed", json!([""])),
            ("loginState", json!([false])),
            ("pageReady", json!(["", ""])),
            ("friendList", json!(["[]"])),
            ("enterChat", json!([true, "", ""])),
            ("sendResult", json!([false, "", ""])),
            ("sendResult2", json!([true, "", "", false])),
            ("backList", json!([true, ""])),
            ("progress", json!([1, 2.5, "", ""])),
            ("error", json!(["", ""])),
            ("log", json!(["", ""])),
            ("chatData", json!([""])),
            ("chatDataAppend", json!([""])),
            ("chatDataSupplement", json!([""])),
        ] {
            let a = args.as_array().unwrap();
            assert!(valid_bridge_payload(name, a), "{name}");
            assert!(!valid_bridge_payload(name, &a[1..]));
            let mut extra = a.clone();
            extra.push(json!(""));
            assert!(!valid_bridge_payload(name, &extra));
            for i in 0..a.len() {
                for wrong in [
                    json!(null),
                    json!([]),
                    json!({}),
                    json!("x"),
                    json!(1),
                    json!(true),
                ] {
                    if std::mem::discriminant(&a[i]) == std::mem::discriminant(&wrong) {
                        continue;
                    }
                    let mut bad = a.clone();
                    bad[i] = wrong;
                    assert!(!valid_bridge_payload(name, &bad), "{name} #{i}");
                }
            }
        }
        assert!(!valid_bridge_payload("constructor", &[]));
        assert!(!valid_bridge_payload("sendResult2", &vec![json!("x"); 21]));
    }
    #[test]
    fn utf16_and_utf8_budgets() {
        let exact = json!("😀".repeat(32768));
        assert!(valid_bridge_payload("log", &[exact.clone(), exact]));
        assert!(!valid_bridge_payload(
            "qrFailed",
            &[json!("😀".repeat(32768) + "!")]
        ));
        assert!(!valid_bridge_payload(
            "chatData",
            &[json!("x".repeat(65537))]
        ));
        assert!(!valid_bridge_payload(
            "log",
            &[json!("中".repeat(65536)), json!("a".repeat(65535) + "é")]
        ));
        assert!(!valid_bridge_payload(
            "qr",
            &[json!("中".repeat(65536)), json!("中".repeat(22000))]
        ));
    }
    fn friends(data: Value) -> bool {
        valid_bridge_payload("friendList", &[json!(data.to_string())])
    }
    #[test]
    fn rows_and_fields() {
        let row = json!({"nickname":"😀".repeat(100),"id":"a","avatarUrl":"u","lastMessage":"a".repeat(2048),
            "lastTimeText":"t","hasSpark":true,"unread":false,"domIndex":0});
        assert!(friends(json!([row])));
        for (k, v) in row.as_object().unwrap() {
            let mut bad = row.clone();
            bad[k] = if v.is_string() { json!(0) } else { json!("1") };
            assert!(!friends(json!([bad])));
        }
        for bad in [
            json!(null),
            json!([]),
            json!({}),
            json!({"nickname":"n","__proto__":""}),
            json!({"nickname":"n","extra":0}),
            json!({"nickname":"😀".repeat(101)}),
            json!({"nickname":"a","id":"中".repeat(2049)}),
        ] {
            assert!(!friends(json!([bad])));
        }
        assert!(!friends(json!({})));
        assert!(!valid_bridge_payload("friendList", &[json!("[")]));
        assert!(friends(json!(vec![json!({"nickname":"a"}); 500])));
        // Row limit follows identity deduplication in guard_friend_list.
        assert!(friends(json!(vec![json!({"nickname":"a"}); 501])));
    }
    #[test]
    fn large_requested_list_normalizes_before_truncation() {
        let mut rows: Vec<_> = (0..510)
            .map(|i| json!({"nickname":format!("F{i}"),"lastMessage":"x".repeat(120)}))
            .collect();
        rows.insert(1, rows[0].clone());
        let payload = json!(rows).to_string();
        assert!(payload.len() > BRIDGE_MAX_ARG_LEN);
        let raw = json!({"name":"parseResult","args":[payload,uuid::Uuid::new_v4().to_string()]})
            .to_string();
        let msg = Message::parse("https://www.douyin.com/chat", &raw).unwrap();
        let rows: Vec<Value> = serde_json::from_str(msg.args[0].as_str().unwrap()).unwrap();
        let result =
            douyin_xuhuohua_helper::core::friends::guard_friend_list(&rows, msg.args[0].as_str());
        assert!(result.rows_truncated);
        assert_eq!(result.friends[499]["nickname"], "F499");
    }
    #[test]
    fn damaged_bridge_snapshot_keeps_length() {
        let raw = json!({"name":"friendList","args":["[".repeat(65537)]}).to_string();
        let msg = Message::parse("https://www.douyin.com/chat", &raw).unwrap();
        let list =
            douyin_xuhuohua_helper::core::friends::guard_friend_list(&[], msg.args[0].as_str());
        assert!(list.payload_truncated && list.friends.is_empty());
    }
    #[test]
    fn origin_envelope_and_rate() {
        let msg = r#"{"name":"loginState","args":[true]}"#;
        for u in [
            "https://evil.com",
            "https://bytedance.net",
            "http://douyin.com",
        ] {
            assert!(Message::parse(u, msg).is_none());
        }
        let src = "https://www.douyin.com/chat";
        assert!(Message::parse(src, msg).is_some());
        for s in [
            "null",
            "[]",
            r#"{"name":"log","args":{}}"#,
            r#"{"name":"loginState","args":[true],"x":0}"#,
        ] {
            assert!(Message::parse(src, s).is_none());
        }
        let mut rate = Rate::default();
        for _ in 0..200 {
            assert!(rate.accepts(&[]));
        }
        assert!(!rate.accepts(&[]));
        rate.start = Some(Instant::now() - Duration::from_secs(2));
        let data = [json!("a".repeat(65536))];
        for _ in 0..16 {
            assert!(rate.accepts(&data));
        }
        assert!(!rate.accepts(&data));
    }
}
