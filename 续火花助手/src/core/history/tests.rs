use super::*;
use crate::core::test_dir;
use std::fs;

#[test]
fn b1_c6_d7_sent_log_cleans_dirty_keys_and_counts_people_by_local_day() {
    let dir = test_dir();
    let date = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
    let p = dir.path().join("send-log.json");
    fs::write(
        &p,
        format!(
            "\u{feff}{}",
            json!({"a":{"星  河":"2024-02-28"," 星\u{200b} 河 ":"2024-02-29","月":"2024-02-28"}})
        ),
    )
    .unwrap();
    let mut log = SendLogStore::new(dir.path());
    assert!(log.was_sent_on("a", "星 河", date));
    assert!(!log.was_sent_on("b", "星 河", date));
    let list = [
        json!({"nickname":"星 河"}),
        json!({"nickname":" 星\u{200b} 河"}),
        json!({"nickname":"月"}),
    ];
    let flagged = log.with_sent_on("a", &list, date);
    assert_eq!(flagged[0]["sentToday"], true);
    assert_eq!(flagged[1]["sentToday"], true);
    assert_eq!(flagged[2]["sentToday"], false);
    assert_eq!(count_sent_friends(&flagged), 1);
    assert!(list[0].get("sentToday").is_none());
    log.mark_sent_on("a", " 星\u{200b}  河 ", date).unwrap();
    let next = date.succ_opt().unwrap();
    log.mark_sent_on("b", "星 河", next).unwrap();
    let mut log = SendLogStore::new(dir.path());
    let a = &log.load_send_log()["a"];
    assert_eq!(a.len(), 2);
    assert_eq!(a["星 河"], "2024-02-29");
    assert!(!log.was_sent_on("a", "星 河", next));
    assert!(log.was_sent_on("b", "星 河", next));
    log.remove_send_log_account("a").unwrap();
    let log = SendLogStore::new(dir.path());
    assert!(!log.was_sent_on("a", "星 河", date));
    assert!(log.was_sent_on("b", "星 河", next));
}

#[test]
fn d4_no_targets_or_no_attempt_does_not_create_file() {
    let dir = test_dir();
    let mut hist = SendHistoryStore::new(dir.path());
    for (total, ok) in [(0, 1), (-1, 1), (3, 0)] {
        hist.record_send_history(
            "a",
            SendCounts {
                total,
                ok,
                ..Default::default()
            },
        )
        .unwrap();
    }
    assert!(!dir.path().join("send-history.json").exists());
    assert!(hist.load_send_history().is_empty());
}

#[test]
fn d4_pure_skip_preserves_results_local_day_and_utc_at() {
    let dir = test_dir();
    let mut hist = SendHistoryStore::new(dir.path());
    let now = DateTime::parse_from_rfc3339("2025-01-01T00:10:00+08:00").unwrap();
    let first = SendCounts {
        total: 3,
        ok: 2,
        fail: 1,
        skipped: 0,
    };
    hist.record_send_history_at("a", first, now).unwrap();
    for skipped in [3, 1] {
        hist.record_send_history_at(
            "a",
            SendCounts {
                total: skipped,
                skipped,
                ..Default::default()
            },
            now + chrono::Duration::minutes(skipped),
        )
        .unwrap();
    }
    let disk: Value = read_json(&dir.path().join("send-history.json")).unwrap();
    assert_eq!(
        disk["a"]["2025-01-01"],
        json!({
            "ok":2,"fail":1,"total":3,"skipped":3,"status":"fail","at":"2024-12-31T16:11:00.000Z"
        })
    );
    let hist = SendHistoryStore::new(dir.path());
    assert_eq!(
        hist.get_send_history("a")["2025-01-01"].counts,
        SendCounts {
            skipped: 3,
            ..first
        }
    );
}

#[test]
fn d4_last_run_replaces_and_calendar_clears_one_account() {
    let dir = test_dir();
    let mut hist = SendHistoryStore::new(dir.path());
    let now = DateTime::parse_from_rfc3339("2025-01-01T23:59:59+08:00").unwrap();
    let ok = SendCounts {
        total: 1,
        ok: 1,
        ..Default::default()
    };
    let fail = SendCounts {
        total: 1,
        fail: 1,
        ..Default::default()
    };
    hist.record_send_history_at("a", fail, now).unwrap();
    hist.record_send_history_at("a", ok, now).unwrap();
    hist.record_send_history_at("a", fail, now + chrono::Duration::seconds(1))
        .unwrap();
    hist.record_send_history_at("b", fail, now).unwrap();
    assert_eq!(hist.get_send_history("a")["2025-01-01"].status, "ok");
    assert_eq!(hist.get_send_history("a")["2025-01-02"].status, "fail");
    hist.clear_send_history("a").unwrap();
    let hist = SendHistoryStore::new(dir.path());
    assert!(hist.get_send_history("a").is_empty());
    assert_eq!(hist.get_send_history("b")["2025-01-01"].counts, fail);
}
