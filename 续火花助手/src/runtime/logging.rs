use chrono::Local;
use regex::Regex;
use std::{
    backtrace::Backtrace,
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Paths {
    pub data: PathBuf,
    pub partitions: PathBuf,
    pub isolated: bool,
}

impl Paths {
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> io::Result<Self> {
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == "--data-dir" {
                let value = args
                    .next()
                    .filter(|p| !p.is_empty() && !p.to_string_lossy().starts_with("--"))
                    .ok_or_else(|| io::Error::other("--data-dir 缺少目录"))?;
                let data = std::path::absolute(value)?;
                return Ok(Self {
                    partitions: data.join("WebView2Partitions"),
                    data,
                    isolated: true,
                });
            }
        }
        if cfg!(test) {
            return Err(io::Error::other("测试必须传入 --data-dir"));
        }
        let base =
            PathBuf::from(env::var_os("APPDATA").ok_or_else(|| io::Error::other("缺少 APPDATA"))?)
                .join("douyin-xuhuohua-helper");
        Ok(Self {
            data: base.join("data"),
            partitions: base.join("WebView2Partitions"),
            isolated: false,
        })
    }

    pub fn partition(&self, id: &str) -> Result<PathBuf, String> {
        crate::douyin_webview::label(id)?;
        Ok(self.partitions.join(format!("dsh-{id}")))
    }
}

const LIMIT: u64 = 5 * 1024 * 1024;
pub struct Logs {
    dir: PathBuf,
    writer: Mutex<()>,
    last_crash: Mutex<Option<Instant>>,
}
impl Logs {
    pub fn new(data: &Path) -> Self {
        Self {
            dir: data.join("logs"),
            writer: Mutex::new(()),
            last_crash: Mutex::new(None),
        }
    }
    fn append(&self, name: &str, keep: usize, line: &str) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(name);
        if path
            .metadata()
            .is_ok_and(|m| m.len() + line.len() as u64 + 1 > LIMIT)
        {
            for i in (1..=keep).rev() {
                let old = if i == 1 {
                    path.clone()
                } else {
                    self.dir.join(format!("{name}.{}", i - 1))
                };
                let new = self.dir.join(format!("{name}.{i}"));
                if old.try_exists()? {
                    fs::rename(old, new)?;
                }
            }
        }
        let mut f = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(f, "{line}")
    }
    pub fn app(&self, level: &str, msg: &str) {
        let _lock = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let line = format!(
            "{} [{}] {}",
            Local::now().format("%F %T"),
            level.to_uppercase(),
            msg
        );
        if let Err(e) = self.append("app.log", 2, &line) {
            eprintln!("app.log 写入失败 {e}")
        }
    }
    fn crash(&self, now: Instant, detail: impl FnOnce() -> String) {
        let Ok(mut last) = self.last_crash.try_lock() else {
            return;
        };
        if last.is_some_and(|at| now.duration_since(at) < Duration::from_secs(5)) {
            return;
        }
        *last = Some(now);
        let _ = self.append("crash.log", 1, &format!("{} {}", Local::now(), detail()));
    }
    pub fn install(self: &Arc<Self>) {
        let logs = self.clone();
        std::panic::set_hook(Box::new(move |info| {
            // A panic payload can include serialized page state or a message. Record only site + stack.
            logs.crash(Instant::now(), || {
                format!(
                    "panic at {:?}\n{}",
                    info.location(),
                    Backtrace::force_capture()
                )
            });
        }));
    }
}

pub fn bridge_log(level: &str, msg: &str) -> Option<(&'static str, String)> {
    static NOISY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"CHAT-DIAG|IMGS#|QR-ELS|LOGIN-BTNS|DIALOGS#|FINGERPRINT|\[scroll\]|CHAT-LIST-DIAG",
        )
        .unwrap()
    });
    static INTERESTING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("登录|二维码|解析|会话|发送|完成|失败|超时|找不到|进度|任务|注入|已登录|未登录")
            .unwrap()
    });
    let (level, n) = match level {
        "debug" => return None,
        _ if msg.starts_with("FINGERPRINT:") => ("info", 1500),
        "error" => ("error", 1500),
        "warn" if NOISY.is_match(msg) => return None,
        "warn" => ("warn", 1500),
        _ if INTERESTING.is_match(msg) => ("info", 300),
        _ => return None,
    };
    Some((level, msg.chars().take(n).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_paths() {
        let d = crate::test_support::test_dir();
        assert!(Paths::parse([]).is_err());
        assert!(Paths::parse(["--data-dir".into()]).is_err());
        let p = Paths::parse(["--data-dir".into(), d.path().into()]).unwrap();
        assert_eq!(p.data, d.path());
        assert_eq!(
            p.partition("a").unwrap(),
            d.path().join("WebView2Partitions/dsh-a")
        );
        assert!(p.partition("../b").is_err());
    }
    #[test]
    fn rotation_and_throttle() {
        let d = crate::test_support::test_dir();
        let l = Logs::new(d.path());
        fs::create_dir_all(&l.dir).unwrap();
        let grow = |name: &str, n: u8| {
            let mut f = fs::File::create(l.dir.join(name)).unwrap();
            f.write_all(&[n]).unwrap();
            f.set_len(LIMIT + 1).unwrap();
        };
        for i in 1..=3 {
            grow("app.log", i);
            l.app("info", "test");
        }
        assert_eq!(fs::read(l.dir.join("app.log.2")).unwrap()[0], 2);
        assert_eq!(fs::read(l.dir.join("app.log.1")).unwrap()[0], 3);
        assert!(!l.dir.join("app.log.3").exists());
        let t = Instant::now();
        grow("crash.log", 1);
        l.crash(t, || "first".into());
        l.crash(t + Duration::from_millis(4999), || panic!("未节流"));
        grow("crash.log", 2);
        l.crash(t + Duration::from_secs(5), || "again".into());
        assert_eq!(fs::read(l.dir.join("crash.log.1")).unwrap()[0], 2);
        assert!(fs::read_to_string(l.dir.join("crash.log"))
            .unwrap()
            .contains("again"));
        assert!(!l.dir.join("crash.log.2").exists());
    }
    #[test]
    fn filters() {
        assert_eq!(
            bridge_log("warn", "FINGERPRINT:CHAT-DIAG").unwrap().0,
            "info"
        );
        assert_eq!(bridge_log("error", "CHAT-DIAG").unwrap().0, "error");
        for msg in [
            "CHAT-DIAG",
            "IMGS#",
            "QR-ELS",
            "LOGIN-BTNS",
            "DIALOGS#",
            "x FINGERPRINT",
            "[scroll]",
            "CHAT-LIST-DIAG",
        ] {
            assert!(bridge_log("warn", msg).is_none());
        }
        assert!(bridge_log("debug", "发送完成").is_none());
        assert!(bridge_log("info", "test").is_none());
        assert_eq!(
            bridge_log("info", &"登录".repeat(500))
                .unwrap()
                .1
                .chars()
                .count(),
            300
        );
        assert_eq!(
            bridge_log("warn", &"中".repeat(1800))
                .unwrap()
                .1
                .chars()
                .count(),
            1500
        );
    }
}
