use super::*;
use crate::core::test_dir;

#[test]
fn nick_avatar_and_presence_normalization() {
    assert_eq!(
        norm_friend_nick("  a\u{200b}\u{200c}\u{200d}\u{200e}\u{200f}\u{feff}b\t c\n"),
        "ab c"
    );
    for bad in [
        "DATA:image/png;base64,test",
        "https://www.douyin.com",
        "http://douyin.com/?a",
        "https://a.b.douyin.com/chat/x",
        "https://douyin.com/messages",
        "https://douyin.com/jingxuan#x",
        "/flame_icon/a",
        "/FIRE",
        "/spark",
        "huohua",
        "emoji",
        "gray_normal",
        "lit_normal",
        "/icons/a",
        "/icon/a",
        "a_icon.png",
        "icon_",
        "icon-",
    ] {
        assert_eq!(norm_friend_avatar(bad), "", "{bad}");
    }
    assert_eq!(
        norm_friend_avatar(" https://cdn/user_iconic.png?fire#spark "),
        "https://cdn/user_iconic.png"
    );
    assert_eq!(friend_avatar_key("https://p3.example/a/b?x=1"), "/a/b");
    assert_eq!(friend_avatar_key("HTTPS://测试.example/图像?签名"), "/图像");
    assert_eq!(friend_avatar_key("https://p11.example/a/b#size"), "/a/b");
    assert_eq!(
        friend_avatar_key("https://cdn/aweme_default_avatar.png?1"),
        ""
    );
    assert!(!is_default_avatar_url("/real?x=/aweme_default_avatar.png"));
    for unit in ["分钟", "小时", "天", "周", "个月", "月"] {
        assert!(is_presence_text(&format!(" 12  {unit}内在线 ")));
    }
    assert!(is_presence_text("在线"));
    for msg in ["刚刚在线", "在线吗", "一分钟内在线", "3秒内在线"] {
        assert!(!is_presence_text(msg));
    }
}

#[test]
fn c1_thirteen_to_seven_first_seen_and_consecutive_indices() {
    let mut rows:Vec<_>=(0..7).map(|i|json!({"nickname":format!("甲{i}"),"avatarUrl":format!("/a{i}"),"id":"","domIndex":22})).collect();
    rows.extend_from_within(0..6);
    assert_eq!(rows.len(), 13);
    let out = dedupe_friends(&rows);
    assert_eq!(out.len(), 7);
    for (i, row) in out.iter().enumerate() {
        assert_eq!(row["nickname"], format!("甲{i}"));
        assert_eq!(row["domIndex"], i);
    }
    assert_eq!(dedupe_friends(&out), out);
}

#[test]
fn c2_weak_degraded_and_strong_priority() {
    let a = json!({"nickname":"甲","avatarUrl":"/flame.png","lastMessage":"在线","hasSpark":true});
    let b = json!({"nickname":" 甲\u{200b}","id":" A ","avatarUrl":"https://cdn/a","lastMessage":"hello","lastTimeText":"昨天","unread":true});
    assert!(!friend_has_identity(&a));
    assert!(friends_weak_same(&a, &b));
    assert_eq!(friend_fingerprints(&b), ["id:A", "na:甲|/a"]);
    let out = dedupe_friends(&[
        a,
        b.clone(),
        Value::Null,
        json!({}),
        json!({"nickname":"\u{feff}"}),
    ]);
    assert_eq!(out.len(), 1);
    for k in ["id", "avatarUrl", "lastMessage", "lastTimeText", "unread"] {
        assert_eq!(out[0][k], b[k]);
    }
    assert_eq!(out[0]["hasSpark"], true);
    let c = json!({"nickname":"甲","lastMessage":"新消息","lastTimeText":"今天"});
    let d = json!({"nickname":"甲","lastMessage":"旧消息","lastTimeText":"昨天"});
    assert_eq!(dedupe_friends(&[c.clone(), d.clone()]).len(), 2);
    assert_eq!(dedupe_friends(&[b, c, d]).len(), 1);
    let rows = [
        json!({"nickname":"甲","lastMessage":"x"}),
        json!({"nickname":"乙","id":"a"}),
        json!({"nickname":"甲","id":"a","unread":true}),
    ];
    let out = dedupe_friends(&rows);
    assert_eq!(out.len(), 2);
    assert_eq!(out[1]["unread"], true);
}

#[test]
fn c2_c3_real_namesakes_never_guess() {
    for (a, b) in [
        (
            json!({"id":"1","avatarUrl":"/a"}),
            json!({"id":"2","avatarUrl":"/a"}),
        ),
        (json!({"avatarUrl":"/a"}), json!({"avatarUrl":"/b"})),
        (
            json!({"id":"1","avatarUrl":"/a"}),
            json!({"avatarUrl":"/b"}),
        ),
        (json!({"lastTimeText":"A"}), json!({"lastTimeText":"B"})),
        (
            json!({"avatarUrl":"/aweme_default_avatar.png","lastMessage":"a"}),
            json!({"avatarUrl":"/real","lastMessage":"b"}),
        ),
    ] {
        let mut rows = [a, b];
        for r in &mut rows {
            r["nickname"] = json!("甲");
        }
        assert_eq!(dedupe_friends(&rows).len(), 2);
        let resolved = resolve_send_target_id(" 甲", &rows);
        assert!(resolved.ambiguous && resolved.id.is_empty() && !resolved.reason.is_empty());
    }
    for av in ["/aweme_default_avatar.png", "/real", "", "/fire"] {
        let rows = [
            json!({"nickname":"甲","avatarUrl":"/aweme_default_avatar.png"}),
            json!({"nickname":"甲","avatarUrl":av}),
        ];
        assert!(resolve_send_target_id("甲", &rows).ambiguous);
    }
}

#[test]
fn c3_numeric_cache_ids_are_not_missing_or_rounded() {
    let a = json!({"nickname":"甲","id":9007199254740992_u64,"avatarUrl":"/same"});
    let b = json!({"nickname":"甲","id":9007199254740993_u64,"avatarUrl":"/same"});
    let rows = dedupe_friends(&[a, b]);
    assert_eq!(rows.len(), 2);
    assert!(resolve_send_target_id("甲", &rows).ambiguous);
    assert_eq!(
        resolve_send_target_id("甲", &rows[1..]).id,
        "9007199254740993"
    );
    let mut missing = json!({"nickname":"甲"});
    merge_friend_rows(&mut missing, &rows[0]);
    assert_eq!(missing["id"], rows[0]["id"]);
}

#[test]
fn c3_c5_snapshot_identity_cdn_fallback_and_unique_id() {
    let mut rows = [
        json!({"nickname":"甲","avatarUrl":"https://a/u?size=1"}),
        json!({"nickname":"甲","avatarUrl":"https://b/u#s"}),
    ];
    assert_eq!(dedupe_friends(&rows).len(), 1);
    for nick in ["甲", "乙"] {
        let r = resolve_send_target_id(nick, &rows);
        assert!(!r.ambiguous && r.id.is_empty());
    }
    rows[0]["id"] = json!(" 3 ");
    assert_eq!(resolve_send_target_id("甲", &rows).id, "3");
    rows[1]["id"] = json!("3");
    assert_eq!(resolve_send_target_id("甲", &rows).id, "3");
}

#[test]
fn c4_cache_self_heals_keeps_data_on_empty_and_clears_by_account() {
    let dir = test_dir();
    let p = dir.path().join("friends-a.json");
    let row = json!({"nickname":"甲","id":"a"});
    fs::write(&p, format!("\u{feff}[{row},{row},null]")).unwrap();
    let clean = load_cached_friends(dir.path(), "a");
    assert_eq!(clean.len(), 1);
    assert_eq!(read_json::<Vec<Value>>(&p).unwrap(), clean);
    save_cached_friends(dir.path(), "a", &[]).unwrap();
    save_cached_friends(dir.path(), "a", &[json!({})]).unwrap();
    save_cached_friends(dir.path(), "b", &[json!({"nickname":"乙"})]).unwrap();
    assert_eq!(load_cached_friends(dir.path(), "a"), clean);
    clear_cached_friends(dir.path(), "a").unwrap();
    clear_cached_friends(dir.path(), "a").unwrap();
    assert!(!p.exists());
    assert_eq!(load_cached_friends(dir.path(), "b")[0]["nickname"], "乙");
    assert!(save_cached_friends(dir.path(), "../invalid", &clean).is_err());
}

#[test]
fn c5_c7_injection_collects_values_and_bounds_preview() {
    // Static contract for the embedded script. No browser is started.
    let js = include_str!("../../../inject/douyin_auto.js");
    assert!(js.contains("var CHAT_HYDRATE_GRACE_MS = 3000;"));
    let grace = js
        .split_once("return waitListReady(20, 250);")
        .unwrap()
        .1
        .split_once("return scrollAndCollect(scrollCount, scrollDelayMs);")
        .unwrap()
        .0;
    assert!(grace.contains(".then(function (ready)"));
    assert!(grace.contains("var remain = CHAT_HYDRATE_GRACE_MS - (Date.now() - injectedAt);"));
    assert!(grace.contains("if (ready && remain > 0) return sleep(remain);"));
    let collect = js
        .split_once("function collectOnce()")
        .unwrap()
        .1
        .split_once("function waitOne(")
        .unwrap()
        .0;
    assert!(collect.contains("var snap = snapshotItem(items[i])"));
    assert!(collect.contains("findSameSnapshot(snap, all)"));
    assert!(collect.contains("all.push(snap)"));
    assert!(!collect.contains("all.push(items["));
    assert!(js.contains("keys.push('na:' + nick + '|' + avatar)"));
    assert!(js.contains("LAST_MESSAGE_MAX_LEN = 120;"));
    assert!(js.contains(".slice(0, LAST_MESSAGE_MAX_LEN)"));
}

#[test]
fn c6_d6_targets_by_person_keep_first_original_shape() {
    let targets = json!([" 甲 ","甲",{"nickname":"乙","time":"10:00"},"乙\u{200d}",{"nickname":"甲","time":"01:00"},null," ",{}]);
    assert_eq!(
        dedupe_targets(targets.as_array().unwrap()),
        vec![targets[0].clone(), targets[2].clone()]
    );
}

#[test]
fn c7_guard_empty_payload_utf16_and_cap_after_dedup() {
    let raw = "🔥".repeat(32768);
    let g = guard_friend_list(&[], Some(&raw));
    assert!(g.friends.is_empty() && g.payload_truncated && g.warn.unwrap().contains("65536"));
    let g = guard_friend_list(&[json!({"nickname":" "})], Some("[]"));
    assert!(!g.payload_truncated && g.warn.unwrap().contains("不覆盖"));
    let mut rows: Vec<_> = (0..500)
        .map(|i| json!({"nickname":i.to_string()}))
        .collect();
    rows.push(rows[0].clone());
    assert!(guard_friend_list(&rows, None).warn.is_none());
    rows.push(json!({"nickname":"extra"}));
    let g = guard_friend_list(&rows, None);
    assert!(g.rows_truncated && !g.payload_truncated && g.warn.unwrap().contains("501"));
    assert_eq!(g.friends.len(), 500);
    assert_eq!(g.friends[499]["nickname"], "499");
}
