use super::*;
use crate::core::test_dir;
use serde_json::json;

#[test]
fn single_account_migrates_and_strips_global_copies() {
    let raw = json!({
        "targets":[{"nickname":" 星\u{200b}  河 ","time":"07:08","keep":true},"星 河","月"],
        "message":"早","time":"08:00","smtpHost":"host","smtpPort":587,"smtpUser":"sender",
        "smtpPass":"legacy-test","smtpTo":"recipient","notifyOn":true,"quickMessages":["自定"],
        "closeBehavior":"exit","appVersion":"old","smtpPassEnc":"x","smtpPassUndecryptable":true
    });
    let c = migrate_config(&raw);
    assert_eq!(c.active_account_id, "acct-legacy-1");
    let a = &c.accounts[0];
    assert_eq!(a.name, "账号1");
    assert_eq!(a.targets, vec![raw["targets"][0].clone(), json!("月")]);
    assert_eq!(a.friend_times["星 河"], "07:08");
    assert_eq!((&a.message, &a.time), (&"早".into(), &"08:00".into()));
    assert_eq!(c.smtp_port, "587");
    assert_eq!(c.close_behavior, "exit");
    assert!(c.notify_on && c.low_memory_mode && !c.smtp_pass_undecryptable);
    for k in COPIES.into_iter().chain(RUNTIME) {
        assert!(!a.extra.contains_key(k));
    }
}

#[test]
fn legacy_index_active_id_priority_and_bad_fields() {
    let mut raw = json!({"accounts":[{"id":" z ","name":"  ","intervalMs":-1,
        "networkMode":"other","targets":1,"friendTimes":[]},
        {"intervalMs":"1700","intervalMaxMs":0,"networkMode":"auto","auto":1}],"currAcct":1});
    let c = migrate_config(&raw);
    assert_eq!(c.active_account_id, "acct-legacy-2");
    let a = &c.accounts[0];
    assert_eq!(a.name, "账号1");
    assert_eq!(a.interval_ms, 2000);
    assert!(a.friend_times.is_empty() && a.targets.is_empty());
    assert_eq!(a.network_mode, "always");
    let b = &c.accounts[1];
    assert!(b.auto);
    assert_eq!((b.interval_ms, b.interval_max_ms), (1700, 8000));
    assert_eq!(b.network_mode, "auto");
    for id in ["z", "missing"] {
        raw["activeAccountId"] = json!(id);
        assert_eq!(migrate_config(&raw).active_account_id, "z");
    }
    assert!(
        serde_json::from_str::<Config>("{}")
            .unwrap()
            .low_memory_mode
    );
}

#[test]
fn modern_camel_case_and_extra_fields_survive_disk_roundtrip() {
    let dir = test_dir();
    let raw = json!({"activeAccountId":"b","accounts":[{"id":"a"},{"id":"b","name":"B",
        "message":"hi","targets":["人"],"friendTimes":{"人":"19:20"},"time":"10:00",
        "auto":true,"intervalMs":1500,"skipSentToday":true,"networkMode":"auto",
        "secondTimeEnabled":true,"secondTime":"23:10","randomMessage":true,
        "randomInterval":true,"intervalMaxMs":9200,"future":{"x":1},
        "smtpPass":"stale-test","smtpUser":"stale"}],
        "closeBehavior":"exit","autoStart":true,"notifyOn":true,"smtpHost":"host",
        "smtpPort":"465","smtpUser":"user","smtpTo":"to","uiParticles":true,"disableGpu":true,
        "winBounds":{"x":-10,"max":true},"lowMemoryMode":false,"quickMessages":["保留"],
        "qmSeedVer":QM_SEED_VERSION,"unknown":[1,{"ok":false}],"appVersion":"old",
        "smtpPassEnc":"x","smtpPassUndecryptable":true});
    let path = dir.path().join("config.json");
    fs::write(&path, format!("\u{feff}{raw}")).unwrap();
    let c = load_config(dir.path());
    assert!(!c.low_memory_mode);
    save_config(dir.path(), &c).unwrap();
    let disk: Value = read_json(&path).unwrap();
    for (key, value) in raw.as_object().unwrap() {
        if RUNTIME.contains(&key.as_str()) {
            assert!(disk.get(key).is_none());
        } else if key != "accounts" {
            assert_eq!(&disk[key], value, "{key}");
        }
    }
    let mut expected = raw["accounts"][1].clone();
    expected.as_object_mut().unwrap().remove("smtpPass");
    expected.as_object_mut().unwrap().remove("smtpUser");
    assert_eq!(disk["accounts"][1], expected);
    assert!(!disk.to_string().contains("stale-test"));
}

#[test]
fn quick_messages_seed_once_and_respect_deletions() {
    assert_eq!(
        default_config().quick_messages.len(),
        PURE_TEXT_QUICK_MESSAGES.len()
    );
    let mut c = migrate_config(&json!({"quickMessages":["自定",PURE_TEXT_QUICK_MESSAGES[2]]}));
    assert_eq!(c.quick_messages.len(), PURE_TEXT_QUICK_MESSAGES.len() + 1);
    assert_eq!(c.qm_seed_ver, QM_SEED_VERSION);
    c.quick_messages.truncate(1);
    assert_eq!(
        migrate_config(&serde_json::to_value(&c).unwrap()).quick_messages,
        ["自定"]
    );
}

#[test]
fn plaintext_migrates_lazily_via_dpapi_and_can_be_cleared() {
    let dir = test_dir();
    let p = dir.path().join("config.json");
    let legacy = json!({"smtpPass":"测试口令-123","targets":["x"]});
    fs::write(&p, legacy.to_string()).unwrap();
    let c = load_config(dir.path());
    assert_eq!(c.smtp_pass, "测试口令-123");
    assert_eq!(read_json::<Value>(&p).unwrap(), legacy);
    save_config(dir.path(), &c).unwrap();
    let disk: Value = read_json(&p).unwrap();
    assert!(disk["smtpPass"].as_str().unwrap().starts_with("dpapi:"));
    assert!(!disk.to_string().contains("测试口令"));
    let mut reloaded = load_config(dir.path());
    assert_eq!(reloaded.smtp_pass, c.smtp_pass);
    assert!(!reloaded.smtp_pass_undecryptable && reloaded.smtp_pass_enc.is_none());
    reloaded.smtp_pass.clear();
    save_config(dir.path(), &reloaded).unwrap();
    assert_eq!(read_json::<Value>(&p).unwrap()["smtpPass"], "");
}

#[test]
fn e6_unreadable_ciphertext_roundtrips_then_new_value_replaces_it() {
    let dir = test_dir();
    let p = dir.path().join("config.json");
    for raw in ["enc:bGVnYWN5", "dpapi:!!!!", "dpapi:YWJjZA=="] {
        fs::write(&p, json!({"smtpPass":raw}).to_string()).unwrap();
        let mut c = load_config(dir.path());
        assert!(c.smtp_pass.is_empty() && c.smtp_pass_undecryptable);
        assert_eq!(c.smtp_pass_enc.as_deref(), Some(raw));
        c.win_bounds = json!({"x":1});
        save_config(dir.path(), &c).unwrap();
        let on_disk: Value = read_json(&p).unwrap();
        assert_eq!(on_disk["smtpPass"], raw);
        for k in RUNTIME {
            assert!(on_disk.get(k).is_none());
        }
        c.smtp_pass = "replacement-test".into();
        save_config(dir.path(), &c).unwrap();
        assert_eq!(load_config(dir.path()).smtp_pass, "replacement-test");
    }
}

#[test]
fn atomic_replace_and_cleanup_on_failure() {
    let dir = test_dir();
    let p = dir.path().join("子目录").join("a.json");
    let tmp = p.with_extension("json.tmp");
    atomic_write(&p, b"old").unwrap();
    fs::write(&tmp, "orphan").unwrap();
    atomic_write(&p, b"new").unwrap();
    assert_eq!(fs::read(&p).unwrap(), b"new");
    assert!(!tmp.exists());
    let bad = dir.path().join("blocked");
    fs::create_dir(&bad).unwrap();
    assert!(atomic_write(&bad, b"no").is_err());
    assert!(bad.is_dir() && !dir.path().join("blocked.tmp").exists());
}
