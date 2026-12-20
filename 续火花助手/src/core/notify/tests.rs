use super::*;
use tokio::{io::AsyncReadExt, net::TcpListener, time::sleep};
use tokio_rustls::{
    rustls::{pki_types::PrivatePkcs8KeyDer, ServerConfig},
    TlsAcceptor,
};

const TEST_PASS: &str = "假的测试值-987";
async fn listener() -> (TcpListener, Config) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let cfg = Config {
        smtp_host: "127.0.0.1".into(),
        smtp_port: listener.local_addr().unwrap().port().to_string(),
        smtp_user: "from@example.invalid".into(),
        smtp_to: "to@example.invalid，ignored".into(),
        smtp_pass: TEST_PASS.into(),
        ..Default::default()
    };
    (listener, cfg)
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, expected: &str, reply: &str) {
    let mut buf = vec![0; expected.len()];
    s.read_exact(&mut buf).await.unwrap();
    assert_eq!(buf, expected.as_bytes());
    s.write_all(reply.as_bytes()).await.unwrap();
    s.flush().await.unwrap();
}
fn hidden(err: &str) {
    assert!(!err.contains(TEST_PASS));
    assert!(!err.contains(&STANDARD.encode(TEST_PASS)));
}
async fn quick_failure(cfg: &Config) -> String {
    let err = timeout(Duration::from_secs(3), send_email(cfg, "title", "body"))
        .await
        .expect("SMTP server closed; client must not wait for idle timeout")
        .unwrap_err();
    hidden(&err);
    err
}

#[test]
fn message_headers_first_recipient_and_wrapping() {
    for sep in [";", ",", "，"] {
        let body = "你好🔥".repeat(100);
        let msg = build_smtp_message(
            "from\r\n@a",
            &format!("to\n@b {sep}second@b"),
            "标题\r\nBcc: x",
            &body,
        );
        let (head, data) = msg.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("From: <from@a>\r\nTo: <to@b>\r\nSubject: =?UTF-8?B?"));
        assert!(!head.contains("Bcc:") && !head.contains("second"));
        assert!(head.contains(&STANDARD.encode("标题\r\nBcc: x")));
        let lines: Vec<_> = data.split("\r\n").collect();
        assert!(lines.len() > 2 && lines[..lines.len() - 1].iter().all(|l| l.len() == 76));
        assert!(lines.last().unwrap().len() <= 76);
        assert_eq!(STANDARD.decode(lines.concat()).unwrap(), body.as_bytes());
    }
    let exact = build_smtp_message("a", "b", "", &"x".repeat(57));
    assert!(exact.ends_with("\r\n"));
    assert!(exact.contains(&STANDARD.encode("通知")));
}

#[test]
fn error_sanitization_removes_control_format_and_both_secret_forms() {
    let echo = format!(
        "假\u{200b}的测试值-987\r\n\0{} {TEST_PASS}{}",
        STANDARD.encode(TEST_PASS),
        "中".repeat(300)
    );
    let err = safe_error(&echo, TEST_PASS);
    assert_eq!(err.chars().count(), 256);
    assert!(err.starts_with("[已隐藏][已隐藏] [已隐藏]"));
    hidden(&err);
}

#[tokio::test]
async fn e2_no_starttls_never_writes_auth() {
    let (l, c) = listener().await;
    let peer = tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        exchange(&mut s, "", "220 ready\r\n").await;
        exchange(
            &mut s,
            "EHLO localhost\r\n",
            "250-host\r\n250-NOSTARTTLS\r\n250 AUTH LOGIN\r\n",
        )
        .await;
        let mut rest = vec![];
        s.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty());
    });
    let e = quick_failure(&c).await;
    assert!(e.contains("STARTTLS") && e.contains("465（SSL）"));
    peer.await.unwrap();
}

#[tokio::test]
async fn e5_fin_before_greeting_or_during_ehlo_or_partial_line() {
    for stage in 0..3 {
        let (l, c) = listener().await;
        let server = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            if stage > 0 {
                exchange(&mut s, "", "220 ready\r\n").await;
                exchange(
                    &mut s,
                    "EHLO localhost\r\n",
                    if stage == 1 {
                        ""
                    } else {
                        "250-fragment\r\n250 par"
                    },
                )
                .await;
            }
            s.shutdown().await.unwrap();
        });
        assert!(quick_failure(&c).await.contains("关闭"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn e5_bad_reply_never_echoes_any_server_text() {
    for prefix in ["535 ", "220-test\r\n510 ", "garbage ", "100 ", "220!"] {
        let (l, c) = listener().await;
        let server = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            exchange(
                &mut s,
                "",
                &format!(
                    "{prefix}FORBIDDEN {TEST_PASS}\u{200f}{}\r\n",
                    STANDARD.encode(TEST_PASS)
                ),
            )
            .await;
        });
        let e = quick_failure(&c).await;
        assert!(!e.contains("FORBIDDEN"));
        server.await.unwrap();
    }
}

async fn start_tls(s: &mut TcpStream, reply: &str) {
    exchange(s, "", "220-Welcome\r\n220 ready\r\n").await;
    exchange(
        s,
        "EHLO localhost\r\n",
        "250-host\r\n250-sTaRtTlS\r\n250 OK\r\n",
    )
    .await;
    exchange(s, "STARTTLS\r\n", reply).await;
}

#[tokio::test]
async fn starttls_rejects_trailing_plaintext() {
    let (l, c) = listener().await;
    let server = tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        start_tls(&mut s, "220 switch\r\n250 forged\r\n").await;
    });
    assert!(quick_failure(&c).await.contains("多余明文"));
    server.await.unwrap();
}

// A fresh test-only trust root is held entirely in memory. No certificate verifier bypass.
fn tls_pair() -> (TlsAcceptor, TlsConnector) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
    let server = ServerConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key.into())
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    (TlsAcceptor::from(Arc::new(server)), connector(roots))
}

#[derive(Clone, Copy)]
enum Scenario {
    Fin,
    Reject,
    Success,
}
async fn run_tls(implicit: bool, scenario: Scenario) -> Result<SmtpReceipt> {
    let (l, c) = listener().await;
    let (acceptor, tls) = tls_pair();
    let peer = tokio::spawn(async move {
        let (mut tcp, _) = l.accept().await.unwrap();
        if !implicit {
            start_tls(&mut tcp, "220 ready\r\n").await;
        }
        let mut s = acceptor.accept(tcp).await.unwrap();
        if implicit {
            exchange(&mut s, "", "220 hello\r\n").await;
        }
        exchange(&mut s, "EHLO localhost\r\n", "250 AUTH LOGIN\r\n").await;
        exchange(&mut s, "AUTH LOGIN\r\n", "334 user\r\n").await;
        let user = format!("{}\r\n", STANDARD.encode("from@example.invalid"));
        if matches!(scenario, Scenario::Fin) {
            exchange(&mut s, &user, "").await;
            s.shutdown().await.unwrap();
            return;
        }
        exchange(&mut s, &user, "334 pass\r\n").await;
        let pw = format!("{}\r\n", STANDARD.encode(TEST_PASS));
        if matches!(scenario, Scenario::Reject) {
            exchange(&mut s, &pw, &format!("535 {TEST_PASS} {pw}")).await;
            return;
        }
        exchange(&mut s, &pw, "235 OK\r\n").await;
        exchange(&mut s, "MAIL FROM:<from@example.invalid>\r\n", "250 ok\r\n").await;
        exchange(&mut s, "RCPT TO:<to@example.invalid>\r\n", "250 ok\r\n").await;
        exchange(&mut s, "DATA\r\n", "354 go\r\n").await;
        let msg = build_smtp_message("from@example.invalid", "to@example.invalid", "题", "文");
        exchange(&mut s, &format!("{msg}\r\n.\r\n"), "250 queued\r\n").await;
        exchange(&mut s, "QUIT\r\n", "221 bye\r\n").await;
    });
    let res = timeout(
        Duration::from_secs(4),
        send_with(
            &(&c).into(),
            "题",
            "文",
            c.smtp_port.parse().unwrap(),
            implicit,
            tls,
            Limits {
                idle: IDLE,
                total: TOTAL,
            },
        ),
    )
    .await
    .expect("TLS SMTP must settle");
    peer.await.unwrap();
    res
}

#[tokio::test]
async fn e5_auth_fin_and_password_echo_rejection() {
    for implicit in [false, true] {
        let e = run_tls(implicit, Scenario::Fin).await.unwrap_err();
        hidden(&e);
        assert!(e.contains("关闭") || e.contains("读取失败"));
        let e = run_tls(implicit, Scenario::Reject).await.unwrap_err();
        hidden(&e);
        assert!(e.contains("535"));
    }
}

#[tokio::test]
async fn tls_and_starttls_complete_through_quit() {
    for implicit in [false, true] {
        let r = run_tls(implicit, Scenario::Success).await.unwrap();
        assert_eq!(r.status, 250);
    }
}

#[tokio::test]
async fn untrusted_server_certificate_rejected() {
    let (l, c) = listener().await;
    let (acceptor, _) = tls_pair();
    let peer = tokio::spawn(async move {
        let (mut tcp, _) = l.accept().await.unwrap();
        start_tls(&mut tcp, "220 ready\r\n").await;
        assert!(acceptor.accept(tcp).await.is_err());
    });
    assert!(quick_failure(&c).await.contains("TLS 握手失败"));
    peer.await.unwrap();
}

async fn parse(bytes: &str, consumed: usize) -> Result<bool> {
    let (mut writer, reader) = tokio::io::duplex(bytes.len() + 1);
    writer.write_all(bytes.as_bytes()).await.unwrap();
    drop(writer);
    Session::new(reader, consumed, IDLE).reply(250).await
}

#[tokio::test]
async fn byte_budgets_include_crlf_and_prior_plaintext() {
    let fill = "x".repeat(MAX_LINE - 6);
    let exact = format!("250 {fill}\r\n");
    assert!(parse(&exact, 0).await.is_ok());
    assert!(parse(&format!("250 {fill}x\r\n"), 0)
        .await
        .unwrap_err()
        .contains("8 KiB"));
    assert!(parse(&"a".repeat(MAX_LINE), 0)
        .await
        .unwrap_err()
        .contains("8 KiB"));
    let multi = format!("250-{fill}\r\n").repeat(7) + &exact;
    assert_eq!(multi.len(), MAX_REPLY);
    assert!(parse(&multi, MAX_TOTAL - MAX_REPLY).await.is_ok());
    assert!(parse(&multi, MAX_TOTAL - MAX_REPLY + 1)
        .await
        .unwrap_err()
        .contains("256 KiB"));
    assert!(parse(&format!("250-a\r\n{multi}"), 0)
        .await
        .unwrap_err()
        .contains("64 KiB"));
    assert!(parse("250-a\r\n251 b\r\n", 0).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn blocked_write_expires_without_waiting_for_reply() {
    let (client, _stalled_peer) = tokio::io::duplex(1);
    let start = tokio::time::Instant::now();
    let err = Session::new(client, 0, IDLE)
        .command(EHLO, 250)
        .await
        .unwrap_err();
    assert_eq!(err, TIMEOUT);
    assert_eq!(start.elapsed(), Duration::from_secs(20));
}

#[tokio::test]
async fn idle_and_total_timeout_even_with_drip_feed() {
    for drip in [false, true] {
        let (l, c) = listener().await;
        let server = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            loop {
                if drip && s.write_all(b"x").await.is_err() {
                    return;
                }
                sleep(Duration::from_millis(20)).await;
            }
        });
        let limits = Limits {
            idle: Duration::from_millis(300),
            total: Duration::from_millis(520),
        };
        let err = send_with(
            &(&c).into(),
            "",
            "",
            c.smtp_port.parse().unwrap(),
            false,
            default_connector(),
            limits,
        )
        .await
        .unwrap_err();
        server.abort();
        assert!(err.contains(if drip { "总超时" } else { "空闲超时" }));
    }
}
