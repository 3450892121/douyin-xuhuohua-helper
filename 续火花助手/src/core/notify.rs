use super::config::Config;
use base64::{engine::general_purpose::STANDARD, Engine};
use regex::Regex;
use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::{
    rustls::{pki_types::ServerName, ClientConfig, RootCertStore},
    TlsConnector,
};

const MAX_LINE: usize = 8 * 1024;
const MAX_REPLY: usize = 64 * 1024;
const MAX_TOTAL: usize = 256 * 1024;
const IDLE: Duration = Duration::from_secs(20);
const TOTAL: Duration = Duration::from_secs(60);
const CLOSED: &str = "SMTP 连接被对端关闭（未完成发送）";
const TIMEOUT: &str = "SMTP 空闲超时";
const NO_STARTTLS: &str =
    "SMTP 服务器未提供 STARTTLS，为保护授权码已停止发送，请把 SMTP 端口改为 465（SSL）";
const EHLO: &str = "EHLO localhost";
type Result<T> = std::result::Result<T, String>;

pub struct SmtpConfig<'a> {
    pub smtp_host: &'a str,
    pub smtp_port: &'a str,
    pub user: &'a str,
    pub pass: &'a str,
    pub to: &'a str,
}

impl<'a> From<&'a Config> for SmtpConfig<'a> {
    fn from(c: &'a Config) -> Self {
        Self {
            smtp_host: &c.smtp_host,
            smtp_port: &c.smtp_port,
            user: &c.smtp_user,
            pass: &c.smtp_pass,
            to: &c.smtp_to,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct SmtpReceipt {
    pub status: u16,
    pub detail: String,
}

fn header(s: &str) -> String {
    s.trim().replace(['\r', '\n'], "")
}
fn recipient(s: &str) -> String {
    header(s.split([';', ',', '，']).next().unwrap_or_default())
}
pub fn build_smtp_message(user: &str, to: &str, title: &str, content: &str) -> String {
    let subject = STANDARD.encode(if title.is_empty() { "通知" } else { title });
    let mut message = format!(
        "From: <{}>\r\nTo: <{}>\r\nSubject: =?UTF-8?B?{subject}?=\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n",
        header(user),
        recipient(to),
    );
    let encoded = STANDARD.encode(content);
    let mut body = encoded.as_str();
    while body.len() >= 76 {
        // Base64 is ASCII: byte positions are also code point boundaries.
        message.push_str(&body[..76]);
        message.push_str("\r\n");
        body = &body[76..];
    }
    message.push_str(body);
    message
}

pub fn safe_error(reason: &str, pass: &str) -> String {
    static CONTROLS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}]").unwrap());
    let mut msg = CONTROLS.replace_all(reason, "").into_owned();
    let mut secrets = [
        CONTROLS.replace_all(pass, "").into_owned(),
        STANDARD.encode(pass),
    ];
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for secret in secrets {
        if !secret.is_empty() {
            msg = msg.replace(&secret, "[已隐藏]");
        }
    }
    msg.chars().take(256).collect()
}

struct Session<S> {
    stream: BufReader<S>,
    consumed: usize,
    idle: Duration,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    fn new(socket: S, consumed: usize, idle: Duration) -> Self {
        Self {
            stream: BufReader::with_capacity(MAX_LINE, socket),
            consumed,
            idle,
        }
    }

    // Never use read_line/read_until on an untrusted stream without a length cap.
    // All budgets include CRLF and count bytes, not decoded characters.
    async fn reply(&mut self, expected: u16) -> Result<bool> {
        let mut reply_size = 0;
        let mut line = Vec::new();
        let mut starttls = false;
        loop {
            let bytes = timeout(self.idle, self.stream.fill_buf())
                .await
                .map_err(|_| TIMEOUT)?
                .map_err(|_| "SMTP 读取失败")?;
            if bytes.is_empty() {
                return Err(CLOSED.into());
            }
            if self.consumed + bytes.len() > MAX_TOTAL {
                return Err("SMTP 累计响应超过 256 KiB".into());
            }
            let take = bytes
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |n| n + 1);
            if line.len() + take > MAX_LINE {
                return Err("SMTP 单行响应超过 8 KiB".into());
            }
            reply_size += take;
            if reply_size > MAX_REPLY {
                return Err("SMTP 多行响应超过 64 KiB".into());
            }
            line.extend_from_slice(&bytes[..take]);
            self.stream.consume(take);
            self.consumed += take;
            if !line.ends_with(b"\n") {
                if line.len() == MAX_LINE {
                    return Err("SMTP 单行响应超过 8 KiB".into());
                }
                continue;
            }
            // Only local diagnostics and numeric status codes may escape the parser.
            let Some(body) = line.strip_suffix(b"\r\n") else {
                return Err("SMTP 响应格式错误".into());
            };
            if body.len() < 3
                || !(b'2'..=b'5').contains(&body[0])
                || !body[1..3].iter().all(u8::is_ascii_digit)
                || !matches!(body.get(3), None | Some(b' ' | b'-'))
            {
                return Err("SMTP 响应格式错误".into());
            }
            let code = body[..3]
                .iter()
                .fold(0u16, |v, b| 10 * v + u16::from(*b - b'0'));
            if code != expected {
                return Err(format!("SMTP 期望 {expected} 实得 {code}"));
            }
            if let Some(text) = body.get(4..) {
                starttls |= text
                    .trim_ascii()
                    .split(u8::is_ascii_whitespace)
                    .next()
                    .is_some_and(|word| word.eq_ignore_ascii_case(b"STARTTLS"));
            }
            if body.get(3) != Some(&b'-') {
                return Ok(starttls);
            }
            line.clear();
        }
    }

    async fn command(&mut self, cmd: &str, expected: u16) -> Result<bool> {
        for mut bytes in [cmd.as_bytes(), b"\r\n"] {
            while !bytes.is_empty() {
                let n = timeout(self.idle, self.stream.get_mut().write(bytes))
                    .await
                    .map_err(|_| TIMEOUT)?
                    .map_err(|_| "SMTP 写失败")?;
                if n == 0 {
                    return Err(CLOSED.into());
                }
                bytes = &bytes[n..];
            }
        }
        timeout(self.idle, self.stream.get_mut().flush())
            .await
            .map_err(|_| TIMEOUT)?
            .map_err(|_| "SMTP 写失败")?;
        self.reply(expected).await
    }
}

#[derive(Clone, Copy)]
struct Limits {
    idle: Duration,
    total: Duration,
}

async fn transaction(
    cfg: &SmtpConfig<'_>,
    title: &str,
    content: &str,
    port: u16,
    implicit: bool,
    tls: TlsConnector,
    idle: Duration,
) -> Result<SmtpReceipt> {
    let host = cfg.smtp_host.trim();
    let user = header(cfg.user);
    let to = recipient(cfg.to);
    if host.is_empty() || cfg.pass.is_empty() || to.is_empty() {
        return Err("SMTP 需填写 smtpHost/pass/to".into());
    }
    let name = ServerName::try_from(host.to_owned()).map_err(|_| "SMTP 主机名无效")?;
    let socket = timeout(idle, TcpStream::connect((host, port)))
        .await
        .map_err(|_| TIMEOUT)?
        .map_err(|_| "SMTP 连接失败")?;
    let (socket, consumed) = if implicit {
        (socket, 0)
    } else {
        let mut plain = Session::new(socket, 0, idle);
        plain.reply(220).await?;
        if !plain.command(EHLO, 250).await? {
            return Err(NO_STARTTLS.into());
        }
        plain.command("STARTTLS", 220).await?;
        if !plain.stream.buffer().is_empty() {
            return Err("SMTP STARTTLS 响应后存在多余明文".into());
        }
        (plain.stream.into_inner(), plain.consumed)
    };
    let socket = timeout(idle, tls.connect(name, socket))
        .await
        .map_err(|_| TIMEOUT)?
        .map_err(|_| "SMTP TLS 握手失败")?;
    // Authentication is only reachable on a validated TLS stream.
    let mut secure = Session::new(socket, consumed, idle);
    if implicit {
        secure.reply(220).await?;
    }
    secure.command(EHLO, 250).await?;
    secure.command("AUTH LOGIN", 334).await?;
    secure.command(&STANDARD.encode(&user), 334).await?;
    secure.command(&STANDARD.encode(cfg.pass), 235).await?;
    secure.command(&format!("MAIL FROM:<{user}>"), 250).await?;
    secure.command(&format!("RCPT TO:<{to}>"), 250).await?;
    secure.command("DATA", 354).await?;
    let mut message = build_smtp_message(&user, &to, title, content);
    message.push_str("\r\n.");
    secure.command(&message, 250).await?;
    secure.command("QUIT", 221).await?;
    Ok(SmtpReceipt {
        status: 250,
        detail: "SMTP 已发送".into(),
    })
}

async fn send_with(
    cfg: &SmtpConfig<'_>,
    title: &str,
    content: &str,
    port: u16,
    implicit: bool,
    connector: TlsConnector,
    limits: Limits,
) -> Result<SmtpReceipt> {
    timeout(
        limits.total,
        transaction(cfg, title, content, port, implicit, connector, limits.idle),
    )
    .await
    .unwrap_or_else(|_| Err("SMTP 事务总超时".into()))
    .map_err(|e| safe_error(&e, cfg.pass))
}
fn default_connector() -> TlsConnector {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    connector(roots)
}

// Shared with the loopback test server. Keep the Windows build independent
// of a separate CMake/NASM installation and do not install a global provider.
fn tls_provider() -> Arc<tokio_rustls::rustls::crypto::CryptoProvider> {
    #[expect(
        deprecated,
        reason = "rustls 0.23.49 flags ring for lack of post-quantum groups; use its standard TLS 1.2/1.3 defaults"
    )]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

fn connector(roots: RootCertStore) -> TlsConnector {
    let config = ClientConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .expect("ring supports rustls default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}
pub async fn smtp_send(cfg: &SmtpConfig<'_>, title: &str, content: &str) -> Result<SmtpReceipt> {
    let s = cfg.smtp_port.trim();
    let port = if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<u16>()
            .map_err(|_| safe_error("SMTP 端口无效", cfg.pass))?
    } else {
        587
    };
    send_with(
        cfg,
        title,
        content,
        port,
        port == 465,
        default_connector(),
        Limits {
            idle: IDLE,
            total: TOTAL,
        },
    )
    .await
}
pub async fn send_email(cfg: &Config, title: &str, content: &str) -> Result<SmtpReceipt> {
    smtp_send(&cfg.into(), title, content).await
}

#[cfg(test)]
mod tests;
