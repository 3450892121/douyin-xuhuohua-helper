use super::*;
use crate::core::test_dir;
use serde_json::json;
use std::collections::BTreeMap;

#[test]
fn d7_target_then_exact_then_normalized_then_global() {
    let a: Account = serde_json::from_value(json!({
        "targets":[{"nickname":"甲","time":"07:07"},"乙","丙","丁"],
        "friendTimes":{"甲":"01:00"," 乙":"02:00","乙":"03:00","丙\u{200b}":"04:00"}
    }))
    .unwrap();
    let plan = build_friend_schedule(&a);
    assert_eq!(plan.global_nicks, ["丁"]);
    assert_eq!(
        plan.friends
            .iter()
            .map(|f| (f.nick.as_str(), f.time.as_str()))
            .collect::<Vec<_>>(),
        [("甲", "07:07"), ("乙", "03:00"), ("丙", "04:00")]
    );
    assert_eq!(resolve_friend_time(&a, &json!(null)), None);
}

#[test]
fn a5_next_time_all_minutes_and_year_rollover() {
    let day = chrono::NaiveDate::from_ymd_opt(2025, 12, 31).unwrap();
    let target = day.and_hms_opt(9, 1, 0).unwrap();
    for i in 0..1440 {
        let now = day.and_hms_opt(i / 60, i % 60, 0).unwrap();
        let expected = if i < 541 {
            target
        } else {
            target + chrono::Days::new(1)
        };
        assert_eq!(next_time("9:01", now), expected);
    }
    assert_eq!(
        next_time("24:80", target),
        day.succ_opt().unwrap().and_hms_opt(9, 0, 0).unwrap()
    );
    assert_eq!(hhmm_to_minutes(" 9:08 "), 548);
    assert_eq!(hhmm_to_minutes("bad"), 0);
}

#[test]
fn d5_same_day_midnight_and_exact_six_hour_boundary() {
    let items = [
        "22:01", "22:00", "00:01", "03:59", "04:00", "04:01", "09:00", "21:59",
    ]
    .map(|s| SlotItem {
        label: format!("计划{s}"),
        time: s.into(),
    });
    assert_eq!(
        second_slot_order_conflicts("22:00", &items),
        ["计划22:01", "计划00:01", "计划03:59"]
    );
}

#[test]
fn task_script_pads_time_quotes_executable_and_rejects_injection() {
    let dir = test_dir();
    let exe = r"C:\Program Files\助手\XHHelper.exe";
    for invalid in [
        "",
        "09:0",
        "24:00",
        "23:60",
        "1:20 ",
        " 1:20",
        "00:00\r\ncalc",
        "09:00&x",
        "-1:01",
        "+1:01",
        "００:００",
        "9:00\n",
        "000:01",
    ] {
        assert!(
            generate_schtasks_bat(exe, invalid, dir.path()).is_err(),
            "{invalid:?}"
        );
    }
    for path in ["a\r\nb", "a\"b", "a%PATH%", "a&b", "a|b"] {
        assert!(generate_schtasks_bat(path, "00:00", dir.path()).is_err());
    }
    assert!(!dir.path().join("install-task.bat").exists());
    for (input, expected) in [
        ("0:00", "00:00"),
        ("9:03", "09:03"),
        ("19:59", "19:59"),
        ("23:59", "23:59"),
    ] {
        let task = generate_schtasks_bat(exe, input, dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(task.path).unwrap(), task.content);
        assert!(task
            .create
            .contains(&format!("/SC DAILY /ST {expected} /F")));
        assert!(task
            .create
            .contains(r#"/TR "\"C:\Program Files\助手\XHHelper.exe\" --auto""#));
        assert!(task.content.contains(&format!("echo {}", task.delete)));
        assert!(task.content.contains("\r\n"));
    }
}

#[derive(Default)]
struct Mock(BTreeMap<String, String>);
impl RunRegistry for Mock {
    fn entries(&self) -> io::Result<Vec<(String, String)>> {
        Ok(self.0.clone().into_iter().collect())
    }
    fn set(&mut self, name: &str, command: &str) -> io::Result<()> {
        self.0.insert(name.into(), command.into());
        Ok(())
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.0.remove(name);
        Ok(())
    }
}
const EXE: &str = r"C:\抖音续火花助手 免安装版\XHHelper.exe";
#[test]
fn e4_stale_detection_scoped_to_packaged_app() {
    let old = r#""C:\抖音续火花助手-v1\XHHelper.exe" --hidden"#;
    for name in [
        "electron.app.Electron",
        "electron.app.douyin-xuhuohua-helper",
        "old-name",
        RUN_VALUE_NAME,
    ] {
        assert!(is_stale_run_entry(name, old, EXE));
        assert!(!is_stale_run_entry(name, old, r"C:\dev\electron.exe"));
    }
    assert!(!is_stale_run_entry(
        RUN_VALUE_NAME,
        r#""c:/抖音续火花助手 免安装版/xhhelper.EXE" --hidden"#,
        EXE
    ));
    assert!(!is_stale_run_entry(
        "electron.app.Electron",
        r"C:\Other\app.exe",
        EXE
    ));
    assert!(!is_stale_run_entry("other", r"C:\Other\XHHelper.exe", EXE));
}
#[test]
fn e4_shared_name_and_basename_alone_cannot_authorize_cleanup() {
    let mut registry = Mock::default();
    let shared = "electron.app.Electron";
    let other = r#""C:\Other\XHHelper.exe" --hidden"#;
    registry.set(shared, other).unwrap();
    apply_auto_start(&mut registry, EXE, true).unwrap();
    apply_auto_start(&mut registry, EXE, false).unwrap();
    assert_eq!(registry.0[shared], other);
    registry
        .set(shared, &format_autostart_command(EXE))
        .unwrap();
    apply_auto_start(&mut registry, EXE, false).unwrap();
    assert!(registry.0.is_empty());
}

#[test]
fn e4_mock_enable_verify_hidden_disable_and_cleanup() {
    let mut r = Mock::default();
    r.set("electron.app.Electron", r"C:\Other\app.exe").unwrap();
    r.set(
        "electron.app.douyin-xuhuohua-helper",
        &format_autostart_command(EXE),
    )
    .unwrap();
    r.set(RUN_VALUE_NAME, &format!("\"{EXE}\"")).unwrap();
    assert!(!get_auto_start_setting(&r, EXE).unwrap().open_at_login);
    apply_auto_start(&mut r, EXE, true).unwrap();
    assert_eq!(r.0[RUN_VALUE_NAME], format!("\"{EXE}\" --hidden"));
    assert!(get_auto_start_setting(&r, EXE).unwrap().open_at_login);
    assert!(!r.0.contains_key("electron.app.douyin-xuhuohua-helper"));
    r.set("v1", r"C:\抖音续火花助手-v1\XHHelper.exe").unwrap();
    apply_auto_start(&mut r, EXE, false).unwrap();
    assert!(!get_auto_start_setting(&r, EXE).unwrap().open_at_login);
    assert_eq!(r.0.len(), 1);
    assert!(r.0.contains_key("electron.app.Electron"));
}
