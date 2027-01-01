//! Integration tests for Wave 2a SMTP (`lettre` + `minijinja` + `html2text`) and
//! Telegram (`Bot API 10.4` + `telegram-rich` + `media_mode`) channel senders.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::{Value, json};
use tempfile as _;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_test as _;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use feedcourier::channels::smtp::{MAX_EMAIL_HTML_BYTES, SmtpSender, deterministic_message_id};
use feedcourier::channels::telegram::{
    DefaultMediaStreamFetcher, FetchedMedia, MAX_CAPTION_UTF16_UNITS, MAX_MESSAGE_UTF16_UNITS,
    MAX_PHOTO_BYTES, MediaStreamFetcher, TelegramSender, build_compact_card_reply_markup,
    format_compact_card_html, format_compact_card_html_with_locale,
    format_compact_card_html_with_options, format_media_mode_caption,
    format_media_mode_caption_with_locale, parse_mp4_metadata, suppress_telegram_auto_entities,
};
use feedcourier::channels::{
    ChannelConfig, ChannelKind, ChannelSender, CheckpointSink, DeliveryCheckpoint, DeliveryContext,
    DeliveryOutcome, DestinationConfig, RouteOptions, SmtpChannelConfig, SmtpDestinationConfig,
    SmtpSecurity, TelegramCapabilities, TelegramChannelConfig, TelegramDeliveryMode,
    TelegramDestinationConfig,
};
use feedcourier::crypto::sha256_hex;
use feedcourier::db::models::{
    AppLocale, Channel, ChannelDestination, DeliveryTask, DeliveryTaskStatus, Entry, Feed,
    FeedHealthStatus, MediaAttachment, MediaAttachmentKind, Route,
};
use feedcourier::error::{AppError, AppResult};

// =============================================================================
// Shared Fixture Builders
// =============================================================================

fn sample_feed(id: i64, title: &str) -> Feed {
    Feed {
        id,
        url: "https://blog.example.com/rss.xml".to_owned(),
        title: title.to_owned(),
        site_url: Some("https://blog.example.com".to_owned()),
        favicon_url: Some("https://blog.example.com/favicon.ico".to_owned()),
        tags_json: r#"["rust","systems"]"#.to_owned(),
        poll_interval_secs: 1800,
        fetch_full_content: false,
        use_proxy: false,
        etag: None,
        last_modified: None,
        health_status: FeedHealthStatus::Active,
        consecutive_failures: 0,
        next_poll_at: Some(1_770_000_000),
        last_error: None,
        silent_init: true,
        created_at: 1_770_000_000,
        updated_at: 1_770_000_000,
    }
}

fn sample_entry(fp_seed: &str, media: Vec<MediaAttachment>) -> Entry {
    Entry {
        id: 42,
        feed_id: 7,
        fingerprint_sha256: sha256_hex(fp_seed.as_bytes()),
        published_at: Some(1_770_000_600),
        discovered_at: 1_770_000_700,
        payload_purged_at: None,
        title: Some("Zero-Copy Streaming Gateways in Rust".to_owned()),
        canonical_url: Some("https://blog.example.com/posts/zero-copy-rust".to_owned()),
        author: Some("Alice Chen".to_owned()),
        content_html: Some(
            r#"<div class="post"><p>Welcome to <b>FeedCourier</b>! See <a href="/docs">the guide</a>.</p><img src="/assets/diagram.png" alt="Diagram"><script>evil()</script></div>"#
                .to_owned(),
        ),
        first_sentence: Some("Welcome to FeedCourier, a pure-Rust delivery gateway.".to_owned()),
        summary_text: Some(
            "Welcome to FeedCourier, a pure-Rust delivery gateway built for low memory footprint."
                .to_owned(),
        ),
        media_json: Some(serde_json::to_string(&media).expect("serialize media")),
    }
}

fn sample_channel(kind: ChannelKind, capabilities_json: &str) -> Channel {
    Channel {
        id: 11,
        name: "Test Channel".to_owned(),
        kind,
        encrypted_config: Vec::new(),
        credential_group_key: "cred-group-1".to_owned(),
        capabilities_json: capabilities_json.to_owned(),
        min_interval_secs: 10,
        jitter_max_secs: 5,
        hourly_quota: None,
        daily_quota: None,
        use_proxy: false,
        cooldown_until: None,
        enabled: true,
        created_at: 1_770_000_000,
        updated_at: 1_770_000_000,
    }
}

fn sample_destination() -> ChannelDestination {
    ChannelDestination {
        id: 101,
        channel_id: 11,
        name: "Test Destination".to_owned(),
        encrypted_config: Vec::new(),
        enabled: true,
        auto_paused: false,
        created_at: 1_770_000_000,
        updated_at: 1_770_000_000,
    }
}

fn sample_route(id: i64, options: RouteOptions) -> Route {
    Route {
        id,
        name: "Primary Route".to_owned(),
        feed_ids_json: "[7]".to_owned(),
        match_tags_json: "[]".to_owned(),
        channel_id: 11,
        destination_id: 101,
        include_keywords_json: "[]".to_owned(),
        exclude_keywords_json: "[]".to_owned(),
        include_regex: None,
        exclude_regex: None,
        options_json: serde_json::to_string(&options).expect("serialize route options"),
        enabled: true,
        created_at: 1_770_000_000,
        updated_at: 1_770_000_000,
    }
}

fn sample_task(route_id: i64) -> DeliveryTask {
    DeliveryTask {
        id: 99,
        route_id,
        channel_id: 11,
        destination_id: 101,
        entry_id: 42,
        status: DeliveryTaskStatus::Delivering,
        lease_until: Some(1_770_001_000),
        checkpoint_json: None,
        attempt_count: 1,
        next_attempt_at: 1_770_000_700,
        last_status_code: None,
        diagnostic_log: None,
        completed_at: None,
        created_at: 1_770_000_700,
    }
}

#[derive(Default)]
struct RecordingCheckpointSink {
    saved: Mutex<Vec<DeliveryCheckpoint>>,
}

impl RecordingCheckpointSink {
    fn snapshots(&self) -> Vec<DeliveryCheckpoint> {
        self.saved.lock().expect("lock checkpoints").clone()
    }
}

#[async_trait]
impl CheckpointSink for RecordingCheckpointSink {
    async fn save_checkpoint(&self, checkpoint: &DeliveryCheckpoint) -> AppResult<()> {
        self.saved
            .lock()
            .expect("lock checkpoints")
            .push(checkpoint.clone());
        Ok(())
    }
}

// =============================================================================
// 1. SMTP Channel Sender Tests
// =============================================================================

#[test]
fn smtp_headers_force_from_multipart_and_95kib_truncation() {
    let smtp_cfg = SmtpChannelConfig {
        host: "smtp.verified.example.com".to_owned(),
        port: 587,
        username: Some("postmaster@verified.example.com".to_owned()),
        password: Some("secret".to_owned()),
        security: SmtpSecurity::StartTls,
        from_address: "alerts@verified.example.com".to_owned(),
        sender_identity: None,
    };
    let smtp_dest = SmtpDestinationConfig {
        to_addresses: vec![
            "Reader One <reader1@inbox.example.org>".to_owned(),
            "reader2@inbox.example.org".to_owned(),
        ],
        reply_to: Some("noreply@verified.example.com".to_owned()),
    };

    // Include control chars in feed title to verify header sanitization.
    let feed = sample_feed(7, "Rust\r\n  Weekly\tDigest");
    let entry = sample_entry("smtp-entry-1", Vec::new());

    let built1 = SmtpSender::build_entry_email(&smtp_cfg, &smtp_dest, &feed, &entry, 19, None)
        .expect("build email 1");
    let built2 = SmtpSender::build_entry_email(&smtp_cfg, &smtp_dest, &feed, &entry, 19, None)
        .expect("build email 2");

    let expected_msg_id = format!(
        "<fc-{}-r19@verified.example.com>",
        &entry.fingerprint_sha256[..24]
    );
    assert_eq!(built1.message_id, expected_msg_id);
    assert_eq!(
        built1.message_id,
        deterministic_message_id(&entry.fingerprint_sha256, 19, "verified.example.com")
    );
    assert_eq!(
        built1.message_id, built2.message_id,
        "Message-ID must be deterministic across retries"
    );
    assert!(!built1.html_truncated);

    let formatted = String::from_utf8(built1.message.formatted()).expect("valid UTF-8 MIME");
    assert!(
        formatted.contains("Rust Weekly Digest via FeedCourier")
            && formatted.contains("<alerts@verified.example.com>"),
        "Force-From must combine sanitized feed title with strict SPF/DKIM from_address:\n{formatted}"
    );
    assert!(
        formatted.contains("Auto-Submitted: auto-generated\r\n"),
        "missing Auto-Submitted header:\n{formatted}"
    );
    assert!(
        formatted.contains("List-Id: <feed-7.verified.example.com>\r\n"),
        "missing List-Id header:\n{formatted}"
    );
    assert!(
        formatted.contains(&format!("Message-ID: {expected_msg_id}\r\n")),
        "missing deterministic Message-ID header:\n{formatted}"
    );
    assert!(formatted.contains("Reply-To: noreply@verified.example.com\r\n"));
    assert!(formatted.contains("Content-Type: multipart/alternative;"));
    assert!(formatted.contains("Content-Type: text/plain;"));
    assert!(formatted.contains("Content-Type: text/html;"));
    assert!(built1.html_body.contains("max-width:640px"));
    assert!(built1.html_body.contains("Read original →"));
    assert!(built1.plain_body.contains("Welcome to"));
    assert!(built1.plain_body.contains("Read original"));

    // Verify >95 KiB HTML truncation keeps HTML strictly <= MAX_EMAIL_HTML_BYTES with clean tag closure.
    let mut huge_entry = entry.clone();
    huge_entry.title = None; // Also verify fallback subject!
    let mut giant_html = String::from("<article><section><div class=\"content\">");
    for i in 0..2_200 {
        giant_html.push_str(&format!(
            "<p>Paragraph {i}: Memory-safe asynchronous streaming in Rust prevents unbounded heap growth &amp; latency spikes.</p>"
        ));
    }
    giant_html.push_str("</div></section></article>");
    assert!(giant_html.len() > 180 * 1024);
    huge_entry.content_html = Some(giant_html);

    let truncated_email =
        SmtpSender::build_entry_email(&smtp_cfg, &smtp_dest, &feed, &huge_entry, 19, None)
            .expect("build truncated email");
    assert!(truncated_email.html_truncated);
    assert!(
        truncated_email.html_body.len() <= MAX_EMAIL_HTML_BYTES,
        "HTML part ({} bytes) must stay <= {} bytes (95 KiB)",
        truncated_email.html_body.len(),
        MAX_EMAIL_HTML_BYTES
    );
    assert!(
        truncated_email
            .html_body
            .contains("Continue reading original article →"),
        "truncated HTML must contain continuation link"
    );
    assert!(
        truncated_email
            .html_body
            .contains("</div></section></article>"),
        "open HTML tags should be closed cleanly on truncation"
    );
    let truncated_mime = String::from_utf8(truncated_email.message.formatted()).expect("utf8");
    assert!(truncated_mime.contains("Subject: Untitled update from Rust Weekly Digest\r\n"));
}

#[derive(Clone, Copy)]
enum MockSmtpBehavior {
    Accept250,
    Transient421,
    Permanent550,
}

#[derive(Default)]
struct CapturedSmtpSession {
    commands: Vec<String>,
    raw_data: String,
}

async fn spawn_mock_smtp_server(
    behavior: MockSmtpBehavior,
) -> (
    u16,
    Arc<Mutex<Vec<CapturedSmtpSession>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock SMTP listener");
    let port = listener.local_addr().expect("local addr").port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);

    let handle = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (reader_half, mut writer_half) = stream.into_split();
        let mut reader = BufReader::new(reader_half);
        let mut session = CapturedSmtpSession::default();

        let _ = writer_half
            .write_all(b"220 mock.verified.example.com ESMTP FeedCourierTest\r\n")
            .await;

        let mut line = String::new();
        loop {
            line.clear();
            let Ok(n) = reader.read_line(&mut line).await else {
                break;
            };
            if n == 0 {
                break;
            }
            let cmd = line.trim_end_matches(['\r', '\n']).to_owned();
            let upper = cmd.to_ascii_uppercase();
            session.commands.push(cmd);

            if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                let _ = writer_half
                    .write_all(b"250-mock.verified.example.com\r\n250 8BITMIME\r\n")
                    .await;
            } else if upper.starts_with("MAIL FROM:") {
                let _ = writer_half.write_all(b"250 2.1.0 Originator OK\r\n").await;
            } else if upper.starts_with("RCPT TO:") {
                match behavior {
                    MockSmtpBehavior::Permanent550 => {
                        let _ = writer_half
                            .write_all(b"550 5.1.1 <bad@dest.example.org>: Recipient address rejected: User unknown\r\n")
                            .await;
                    }
                    _ => {
                        let _ = writer_half.write_all(b"250 2.1.5 Recipient OK\r\n").await;
                    }
                }
            } else if upper == "DATA" {
                let _ = writer_half
                    .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                    .await;
                loop {
                    line.clear();
                    let Ok(dn) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if dn == 0 || line == ".\r\n" || line == ".\n" {
                        break;
                    }
                    session.raw_data.push_str(&line);
                }
                match behavior {
                    MockSmtpBehavior::Accept250 => {
                        let _ = writer_half
                            .write_all(b"250 2.0.0 Ok: queued as MOCK250\r\n")
                            .await;
                    }
                    MockSmtpBehavior::Transient421 => {
                        let _ = writer_half
                            .write_all(
                                b"421 4.7.0 Upstream rate limit exceeded, retry after 12 seconds\r\n",
                            )
                            .await;
                        break;
                    }
                    MockSmtpBehavior::Permanent550 => {
                        let _ = writer_half
                            .write_all(b"550 5.7.1 Message rejected\r\n")
                            .await;
                    }
                }
            } else if upper == "RSET" {
                let _ = writer_half.write_all(b"250 2.0.0 Reset OK\r\n").await;
            } else if upper == "NOOP" {
                let _ = writer_half.write_all(b"250 2.0.0 OK\r\n").await;
            } else if upper == "QUIT" {
                let _ = writer_half.write_all(b"221 2.0.0 Bye\r\n").await;
                break;
            } else {
                let _ = writer_half.write_all(b"250 OK\r\n").await;
            }
        }

        captured_clone.lock().expect("lock sessions").push(session);
    });

    (port, captured, handle)
}

#[tokio::test]
async fn smtp_live_mock_tcp_handshake_250_421_and_550() {
    let feed = sample_feed(7, "Systems Engineering");
    let entry = sample_entry("smtp-live-fp", Vec::new());
    let channel = sample_channel(ChannelKind::Smtp, "{}");
    let destination = sample_destination();
    let route = sample_route(5, RouteOptions::default());
    let task = sample_task(route.id);

    // 1) 250 OK handshake
    {
        let (port, captured, handle) = spawn_mock_smtp_server(MockSmtpBehavior::Accept250).await;
        let sender = SmtpSender::new();
        let cfg = ChannelConfig::Smtp(SmtpChannelConfig {
            host: "127.0.0.1".to_owned(),
            port,
            username: None,
            password: None,
            security: SmtpSecurity::Plain,
            from_address: "alerts@verified.example.com".to_owned(),
            sender_identity: None,
        });
        let dest_cfg = DestinationConfig::Smtp(SmtpDestinationConfig {
            to_addresses: vec!["reader@dest.example.org".to_owned()],
            reply_to: None,
        });

        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: RouteOptions::default(),
            channel: &channel,
            channel_config: &cfg,
            destination: &destination,
            destination_config: &dest_cfg,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };

        let outcome = sender.send(&ctx).await.expect("send 250");
        match outcome {
            DeliveryOutcome::Delivered {
                status_code,
                checkpoint: Some(DeliveryCheckpoint::Smtp { message_id, .. }),
                ..
            } => {
                assert_eq!(status_code, Some(250));
                assert!(message_id.starts_with("<fc-"));
                assert!(message_id.ends_with("-r5@verified.example.com>"));
            }
            other => panic!("expected Delivered(250), got {other:?}"),
        }

        drop(sender);
        let _ = handle.await;

        let sessions = captured.lock().expect("lock sessions");
        assert_eq!(sessions.len(), 1);
        assert!(
            sessions[0]
                .commands
                .iter()
                .any(|c| c.eq_ignore_ascii_case("MAIL FROM:<alerts@verified.example.com>")),
            "envelope MAIL FROM must match Force-From address: {:?}",
            sessions[0].commands
        );
        assert!(
            sessions[0]
                .commands
                .iter()
                .any(|c| c.eq_ignore_ascii_case("RCPT TO:<reader@dest.example.org>"))
        );
        assert!(
            sessions[0]
                .raw_data
                .contains("Auto-Submitted: auto-generated")
        );
        assert!(
            sessions[0]
                .raw_data
                .contains("List-Id: <dest-101.verified.example.com>"),
            "missing destination-scoped List-Id header:\n{}",
            sessions[0].raw_data
        );
    }

    // 1b) Interactive `send_test` against 250 OK mock relay
    {
        let (port, _captured, handle) = spawn_mock_smtp_server(MockSmtpBehavior::Accept250).await;
        let sender = SmtpSender::new();
        let cfg = ChannelConfig::Smtp(SmtpChannelConfig {
            host: "127.0.0.1".to_owned(),
            port,
            username: None,
            password: None,
            security: SmtpSecurity::Plain,
            from_address: "alerts@verified.example.com".to_owned(),
            sender_identity: None,
        });
        let dest_cfg = DestinationConfig::Smtp(SmtpDestinationConfig {
            to_addresses: vec!["reader@dest.example.org".to_owned()],
            reply_to: None,
        });
        let summary = sender
            .send_test(&cfg, &dest_cfg, false)
            .await
            .expect("send_test 250");
        assert!(summary.contains("250"));
        assert!(summary.contains("alerts@verified.example.com"));
        drop(sender);
        let _ = handle.await;
    }

    // 2) 421 Transient error -> Retry with cooldown_credential_group = true
    {
        let (port, _captured, handle) =
            spawn_mock_smtp_server(MockSmtpBehavior::Transient421).await;
        let sender = SmtpSender::new();
        let cfg = ChannelConfig::Smtp(SmtpChannelConfig {
            host: "127.0.0.1".to_owned(),
            port,
            username: None,
            password: None,
            security: SmtpSecurity::Plain,
            from_address: "alerts@verified.example.com".to_owned(),
            sender_identity: None,
        });
        let dest_cfg = DestinationConfig::Smtp(SmtpDestinationConfig {
            to_addresses: vec!["reader@dest.example.org".to_owned()],
            reply_to: None,
        });

        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: RouteOptions::default(),
            channel: &channel,
            channel_config: &cfg,
            destination: &destination,
            destination_config: &dest_cfg,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };

        let outcome = sender.send(&ctx).await.expect("send 421");
        match outcome {
            DeliveryOutcome::Retry {
                retry_after_secs,
                status_code,
                checkpoint: Some(DeliveryCheckpoint::Smtp { message_id, .. }),
                cooldown_credential_group,
                ..
            } => {
                assert_eq!(status_code, Some(421));
                assert_eq!(retry_after_secs, Some(12));
                assert!(
                    cooldown_credential_group,
                    "421 rate limit must trigger credential group cooldown"
                );
                assert!(message_id.starts_with("<fc-"));
            }
            other => panic!("expected Retry(421), got {other:?}"),
        }

        drop(sender);
        let _ = handle.await;
    }

    // 3) 550 Permanent error -> PermanentFailure
    {
        let (port, _captured, handle) =
            spawn_mock_smtp_server(MockSmtpBehavior::Permanent550).await;
        let sender = SmtpSender::new();
        let cfg = ChannelConfig::Smtp(SmtpChannelConfig {
            host: "127.0.0.1".to_owned(),
            port,
            username: None,
            password: None,
            security: SmtpSecurity::Plain,
            from_address: "alerts@verified.example.com".to_owned(),
            sender_identity: None,
        });
        let dest_cfg = DestinationConfig::Smtp(SmtpDestinationConfig {
            to_addresses: vec!["bad@dest.example.org".to_owned()],
            reply_to: None,
        });

        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: RouteOptions::default(),
            channel: &channel,
            channel_config: &cfg,
            destination: &destination,
            destination_config: &dest_cfg,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };

        let outcome = sender.send(&ctx).await.expect("send 550");
        match outcome {
            DeliveryOutcome::PermanentFailure {
                status_code,
                checkpoint: Some(DeliveryCheckpoint::Smtp { message_id, .. }),
                diagnostic,
            } => {
                assert_eq!(status_code, Some(550));
                assert!(message_id.starts_with("<fc-"));
                assert!(diagnostic.contains("550"));
            }
            other => panic!("expected PermanentFailure(550), got {other:?}"),
        }

        drop(sender);
        let _ = handle.await;
    }
}

// =============================================================================
// 2. Telegram Channel Sender Tests (`wiremock`)
// =============================================================================

#[tokio::test]
async fn telegram_probe_capabilities_10_4_vs_legacy_404() {
    let sender = TelegramSender::new()
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");

    // Case A: Bot API 10.4 server returns `400 Bad Request: chat_id is empty` on `{}` probe
    let modern_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/botTEST_TOKEN/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": {
                "id": 123456,
                "is_bot": true,
                "first_name": "FeedCourier",
                "username": "feedcourier_bot"
            }
        })))
        .mount(&modern_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/botTEST_TOKEN/sendRichMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: chat_id is empty"
        })))
        .mount(&modern_server)
        .await;

    let modern_cfg = TelegramChannelConfig {
        bot_token: "TEST_TOKEN".to_owned(),
        api_base_url: Some(modern_server.uri()),
    };

    let caps = sender
        .probe_capabilities(&modern_cfg, false)
        .await
        .expect("probe 10.4");
    assert!(caps.supports_rich_message);
    assert_eq!(caps.bot_username.as_deref(), Some("feedcourier_bot"));
    assert_eq!(caps.bot_first_name.as_deref(), Some("FeedCourier"));
    assert!(caps.fallback_reason.is_none());
    assert!(caps.probed_at.is_some());

    // Case B: Legacy self-hosted Local Bot API Server `<10.2` returns `404 Not Found`
    let legacy_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/botLEGACY_TOK/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": {
                "id": 654321,
                "is_bot": true,
                "first_name": "LegacyBot",
                "username": "legacy_local_bot"
            }
        })))
        .mount(&legacy_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/botLEGACY_TOK/sendRichMessage"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "ok": false,
            "error_code": 404,
            "description": "Not Found"
        })))
        .mount(&legacy_server)
        .await;

    let legacy_cfg = TelegramChannelConfig {
        bot_token: "LEGACY_TOK".to_owned(),
        api_base_url: Some(legacy_server.uri()),
    };

    let legacy_caps = sender
        .probe_capabilities(&legacy_cfg, false)
        .await
        .expect("probe legacy");
    assert!(!legacy_caps.supports_rich_message);
    assert_eq!(
        legacy_caps.bot_username.as_deref(),
        Some("legacy_local_bot")
    );
    assert!(
        legacy_caps
            .fallback_reason
            .as_deref()
            .is_some_and(|r| r.contains("sendRichMessage"))
    );
}

#[tokio::test]
async fn telegram_rich_message_and_runtime_404_fallback_to_compact_card() {
    let sender = TelegramSender::new()
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");
    let feed = sample_feed(7, "Rust Insider");
    let entry = sample_entry("tg-rich-fp", Vec::new());
    let route_opts = RouteOptions {
        telegram_mode: TelegramDeliveryMode::RichMessage,
        link_preview: false,
        ..RouteOptions::default()
    };
    let route = sample_route(3, route_opts.clone());
    let task = sample_task(route.id);
    let destination = sample_destination();

    // 1) Successful `sendRichMessage` with `telegram-rich` normalization + "Read original" button
    {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/botTOK1/sendRichMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "message_id": 501 }
            })))
            .mount(&server)
            .await;

        let channel = sample_channel(
            ChannelKind::Telegram,
            r#"{"supports_rich_message":true,"bot_username":"fc_bot"}"#,
        );
        let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "TOK1".to_owned(),
            api_base_url: Some(server.uri()),
        });
        let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
            chat_id: "-10012345".to_owned(),
            message_thread_id: Some(88),
        });
        let sink = RecordingCheckpointSink::default();

        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: route_opts.clone(),
            channel: &channel,
            channel_config: &cfg,
            destination: &destination,
            destination_config: &dest_cfg,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: Some(&sink),
            overrides: Default::default(),
            smtp_delivery: None,
        };

        let outcome = sender.send(&ctx).await.expect("sendRichMessage");
        match outcome {
            DeliveryOutcome::Delivered {
                status_code,
                checkpoint:
                    Some(DeliveryCheckpoint::Telegram {
                        next_batch_offset,
                        sent_message_ids,
                        degraded_to_compact,
                    }),
                updated_capabilities,
                ..
            } => {
                assert_eq!(status_code, Some(200));
                assert_eq!(next_batch_offset, 1);
                assert_eq!(sent_message_ids, vec![501]);
                assert!(!degraded_to_compact);
                assert!(updated_capabilities.is_none());
            }
            other => panic!("expected Delivered RichMessage, got {other:?}"),
        }

        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), 1);
        let body_json: Value = serde_json::from_slice(&requests[0].body).expect("json body");
        assert_eq!(body_json["chat_id"], "-10012345");
        assert_eq!(body_json["message_thread_id"], 88);
        let rich_html = body_json["rich_message"]["html"]
            .as_str()
            .expect("rich_message.html");
        assert!(
            rich_html.contains("<h4>Zero-Copy Streaming Gateways in Rust</h4>"),
            "missing plain foreground <h4> header in rich_html: {rich_html}"
        );
        assert!(
            !rich_html.contains("<h1>")
                && !rich_html.contains("<h2>")
                && !rich_html.contains("<h3>"),
            "rich_html must not emit oversized <h1>/<h2>/<h3> article title: {rich_html}"
        );
        assert!(
            rich_html.contains("<footer>Rust Insider · Alice Chen · "),
            "missing native <footer> metadata below title: {rich_html}"
        );
        assert!(
            rich_html.contains("<hr/>"),
            "missing <hr/> divider before body: {rich_html}"
        );
        assert!(
            rich_html.contains("https://blog.example.com/docs"),
            "relative link must be resolved against entry base URL: {rich_html}"
        );
        assert!(
            rich_html.contains("<img src=\"https://blog.example.com/assets/diagram.png\"/>"),
            "inline image must be normalized & lifted to top-level media block: {rich_html}"
        );
        assert!(
            !rich_html.contains("<script>"),
            "scripts must be stripped by telegram-rich: {rich_html}"
        );
        assert!(
            rich_html.contains(
                "<tg-button-row><tg-button type=\"url\" url=\"https://blog.example.com/posts/zero-copy-rust\">Read original</tg-button></tg-button-row>"
            ),
            "missing Read original button row: {rich_html}"
        );
    }

    // 2) Runtime fallback: server returns 404 on `sendRichMessage` -> auto-degrade to `CompactCard`
    {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/botTOK2/sendRichMessage"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "ok": false,
                "error_code": 404,
                "description": "Not Found: method sendRichMessage not found"
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/botTOK2/sendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "message_id": 777 }
            })))
            .mount(&server)
            .await;

        let channel = sample_channel(ChannelKind::Telegram, r#"{"bot_username":"fc_bot"}"#);
        let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "TOK2".to_owned(),
            api_base_url: Some(server.uri()),
        });
        let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
            chat_id: "@rust_news".to_owned(),
            message_thread_id: None,
        });

        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: route_opts.clone(),
            channel: &channel,
            channel_config: &cfg,
            destination: &destination,
            destination_config: &dest_cfg,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };

        let outcome = sender.send(&ctx).await.expect("runtime fallback");
        match outcome {
            DeliveryOutcome::Delivered {
                checkpoint:
                    Some(DeliveryCheckpoint::Telegram {
                        sent_message_ids,
                        degraded_to_compact,
                        ..
                    }),
                updated_capabilities: Some(caps_val),
                ..
            } => {
                assert_eq!(sent_message_ids, vec![777]);
                assert!(
                    degraded_to_compact,
                    "checkpoint must record degraded_to_compact = true"
                );
                let parsed_caps: TelegramCapabilities =
                    serde_json::from_value(caps_val).expect("deserialize updated capabilities");
                assert!(!parsed_caps.supports_rich_message);
                assert_eq!(parsed_caps.bot_username.as_deref(), Some("fc_bot"));
                assert!(parsed_caps.fallback_reason.is_some());
            }
            other => panic!("expected Delivered with fallback capabilities, got {other:?}"),
        }

        let requests = server.received_requests().await.expect("requests");
        assert_eq!(
            requests.len(),
            2,
            "1 sendRichMessage + 1 fallback sendMessage"
        );
        let compact_req: Value = serde_json::from_slice(&requests[1].body).expect("compact json");
        assert_eq!(compact_req["parse_mode"], "HTML");
        assert_eq!(compact_req["link_preview_options"]["is_disabled"], true);
        assert_eq!(
            compact_req["link_preview_options"]["url"],
            "https://blog.example.com/posts/zero-copy-rust"
        );
        let text = compact_req["text"].as_str().expect("text");
        assert!(text.starts_with("<b>Zero-Copy Streaming Gateways in Rust</b>"));
        assert!(
            !text.contains("<blockquote>") && !text.contains("<blockquote "),
            "v0.3.3 CompactCard must use clean direct paragraphs without blockquote: {text}"
        );
        assert!(
            text.contains("<i>Rust Insider · Alice Chen · "),
            "compact card must render bottom italic source/author/time footer: {text}"
        );
        assert_eq!(
            compact_req["reply_markup"]["inline_keyboard"][0][0]["text"],
            "Read original"
        );
        assert_eq!(
            compact_req["reply_markup"]["inline_keyboard"][0][0]["url"],
            "https://blog.example.com/posts/zero-copy-rust"
        );
    }

    // 3) Pre-probed `supports_rich_message == false` skips `sendRichMessage` directly + `send_test`
    {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/botTOK3/getMe"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "id": 9, "is_bot": true, "username": "cached_bot" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/botTOK3/sendRichMessage"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "ok": false,
                "error_code": 404,
                "description": "Not Found"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/botTOK3/sendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "message_id": 888 }
            })))
            .mount(&server)
            .await;

        let channel = sample_channel(
            ChannelKind::Telegram,
            r#"{"supports_rich_message":false,"bot_username":"cached_bot"}"#,
        );
        let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "TOK3".to_owned(),
            api_base_url: Some(server.uri()),
        });
        let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
            chat_id: "987654".to_owned(),
            message_thread_id: None,
        });

        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: route_opts,
            channel: &channel,
            channel_config: &cfg,
            destination: &destination,
            destination_config: &dest_cfg,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };
        let outcome = sender.send(&ctx).await.expect("cached degrade");
        assert!(matches!(
            outcome,
            DeliveryOutcome::Delivered {
                checkpoint: Some(DeliveryCheckpoint::Telegram {
                    degraded_to_compact: true,
                    ..
                }),
                ..
            }
        ));
        let reqs = server.received_requests().await.expect("reqs");
        assert_eq!(
            reqs.len(),
            1,
            "pre-cached supports_rich_message=false must skip sendRichMessage and call only sendMessage"
        );
        assert_eq!(reqs[0].url.path(), "/botTOK3/sendMessage");

        let test_msg = sender
            .send_test(&cfg, &dest_cfg, false)
            .await
            .expect("tg send_test");
        assert!(test_msg.contains("@cached_bot"));
    }

    // 4) CompactCard <= 4096 UTF-16 code unit strict bound + clean direct layout (no blockquote)
    let mut long_entry = entry.clone();
    long_entry.content_html = None;
    long_entry.summary_text = Some("🦀 <Rust & Async> ".repeat(500));
    let compact_html = format_compact_card_html(&feed, &long_entry);
    assert!(
        compact_html.encode_utf16().count() <= MAX_MESSAGE_UTF16_UNITS,
        "CompactCard UTF-16 length {} exceeded 4096",
        compact_html.encode_utf16().count()
    );
    assert!(
        !compact_html.contains("<blockquote") && compact_html.contains("…\n\n<i>"),
        "long CompactCard summary must render cleanly without blockquote and truncate before footer: {compact_html}"
    );
    assert!(
        compact_html.ends_with("</i>"),
        "CompactCard must place italic source/author/time metadata at bottom: {compact_html}"
    );
}

struct SequenceMediaGroupResponder {
    call_count: AtomicUsize,
}

impl Respond for SequenceMediaGroupResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let idx = self.call_count.fetch_add(1, Ordering::SeqCst);
        let body: Value = serde_json::from_slice(&request.body).expect("sendMediaGroup JSON");
        let items = body["media"].as_array().expect("media array");

        match idx {
            // Attempt 1, Batch 0 (10 images) -> 200 OK
            0 => {
                assert_eq!(items.len(), 10);
                let msgs: Vec<Value> = (0..items.len())
                    .map(|i| json!({ "message_id": 1001 + i as i64 }))
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({
                    "ok": true,
                    "result": msgs
                }))
            }
            // Attempt 1, Batch 1 (4 images) -> 429 Too Many Requests (`retry_after: 7`)
            1 => {
                assert_eq!(items.len(), 4);
                ResponseTemplate::new(429).set_body_json(json!({
                    "ok": false,
                    "error_code": 429,
                    "description": "Too Many Requests: retry after 7",
                    "parameters": { "retry_after": 7 }
                }))
            }
            // Attempt 2, Resumed at Batch 1 (ONLY remaining 4 images!) -> 200 OK
            2 => {
                assert_eq!(items.len(), 4);
                let msgs: Vec<Value> = (0..items.len())
                    .map(|i| json!({ "message_id": 1011 + i as i64 }))
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({
                    "ok": true,
                    "result": msgs
                }))
            }
            other => panic!("unexpected sendMediaGroup call #{other}"),
        }
    }
}

#[tokio::test]
async fn telegram_media_mode_caption_14_images_checkpoint_sink_and_429_resume() {
    // 1) Verify strict 3-line minimalist caption rules (including trailing `.` and `。` stripping)
    let feed = sample_feed(7, "Visual Photography");
    let mut zh_entry = sample_entry("caption-zh", Vec::new());
    zh_entry.author = None; // Fallback to `feed.title`
    zh_entry.first_sentence = Some("这是一段按 Unicode 切分的首句测试。".to_owned());
    let cap_en = format_media_mode_caption(&feed, &zh_entry, MAX_CAPTION_UTF16_UNITS);
    assert_eq!(
        cap_en,
        "Visual Photography\n这是一段按 Unicode 切分的首句测试\n<a href=\"https://blog.example.com/posts/zero-copy-rust\">Link</a>"
    );
    let cap_zh = format_media_mode_caption_with_locale(
        &feed,
        &zh_entry,
        MAX_CAPTION_UTF16_UNITS,
        AppLocale::ZhCn,
    );
    assert_eq!(
        cap_zh,
        "Visual Photography\n这是一段按 Unicode 切分的首句测试\n<a href=\"https://blog.example.com/posts/zero-copy-rust\">链接</a>"
    );

    let mut no_url_entry = sample_entry("caption-en", Vec::new());
    no_url_entry.canonical_url = None;
    let cap_no_url = format_media_mode_caption(&feed, &no_url_entry, MAX_CAPTION_UTF16_UNITS);
    assert_eq!(
        cap_no_url,
        "Alice Chen\nWelcome to FeedCourier, a pure-Rust delivery gateway"
    );

    // 2) 0-media fallback -> calls `sendMessage` with 3-line text
    let sender = TelegramSender::new()
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");
    let media_opts = RouteOptions {
        telegram_mode: TelegramDeliveryMode::MediaMode,
        link_preview: true,
        ..RouteOptions::default()
    };
    let route = sample_route(8, media_opts.clone());
    let task = sample_task(route.id);
    let channel = sample_channel(ChannelKind::Telegram, "{}");
    let destination = sample_destination();

    {
        let zero_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/botTOK_ZERO/sendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "message_id": 301 }
            })))
            .mount(&zero_server)
            .await;

        let zero_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "TOK_ZERO".to_owned(),
            api_base_url: Some(zero_server.uri()),
        });
        let zero_dest = DestinationConfig::Telegram(TelegramDestinationConfig {
            chat_id: "12345".to_owned(),
            message_thread_id: None,
        });
        let zero_entry = sample_entry("zero-media", Vec::new());
        let ctx = DeliveryContext {
            task: &task,
            entry: &zero_entry,
            feed: &feed,
            route: &route,
            route_options: media_opts.clone(),
            channel: &channel,
            channel_config: &zero_cfg,
            destination: &destination,
            destination_config: &zero_dest,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };
        let outcome = sender.send(&ctx).await.expect("0-media send");
        assert!(matches!(outcome, DeliveryOutcome::Delivered { .. }));

        let reqs = zero_server.received_requests().await.expect("reqs");
        assert_eq!(reqs.len(), 1);
        let body: Value = serde_json::from_slice(&reqs[0].body).expect("json");
        assert_eq!(body["parse_mode"], "HTML");
        assert_eq!(
            body["text"],
            "Alice Chen\nWelcome to FeedCourier, a pure-Rust delivery gateway\n<a href=\"https://blog.example.com/posts/zero-copy-rust\">Link</a>"
        );
        assert_eq!(body["link_preview_options"]["is_disabled"], false);
    }

    // 3) 14 images (`>10` batched media): Batch 0 (10) flushes `next_batch_offset = 1` to
    //    `CheckpointSink`, Batch 1 (4) hits `429 retry_after: 7`, and retry resumes at `offset = 1`!
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOK_BATCH/sendMediaGroup"))
        .respond_with(SequenceMediaGroupResponder {
            call_count: AtomicUsize::new(0),
        })
        .mount(&server)
        .await;

    let fourteen_images: Vec<MediaAttachment> = (1..=14)
        .map(|n| MediaAttachment {
            url: format!("https://cdn.example.com/gallery/img{n:02}.jpg"),
            mime_type: Some("image/jpeg".to_owned()),
            kind: MediaAttachmentKind::Image,
            length_bytes: Some(120_000),
            caption: None,
            poster_url: None,
        })
        .collect();
    let entry_14 = sample_entry("batch-14", fourteen_images);

    let batch_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_BATCH".to_owned(),
        api_base_url: Some(server.uri()),
    });
    let batch_dest = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100777".to_owned(),
        message_thread_id: Some(9),
    });

    let sink_attempt1 = RecordingCheckpointSink::default();
    let ctx1 = DeliveryContext {
        task: &task,
        entry: &entry_14,
        feed: &feed,
        route: &route,
        route_options: media_opts.clone(),
        channel: &channel,
        channel_config: &batch_cfg,
        destination: &destination,
        destination_config: &batch_dest,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: Some(&sink_attempt1),
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let outcome1 = sender.send(&ctx1).await.expect("attempt 1");
    let saved_after_attempt1 = sink_attempt1.snapshots();
    assert_eq!(
        saved_after_attempt1.len(),
        1,
        "CheckpointSink must flush Batch 0 completion BEFORE attempting Batch 1"
    );
    let expected_mid_cp = DeliveryCheckpoint::Telegram {
        next_batch_offset: 1,
        sent_message_ids: (1001..=1010).collect(),
        degraded_to_compact: false,
    };
    assert_eq!(saved_after_attempt1[0], expected_mid_cp);

    let retry_checkpoint = match outcome1 {
        DeliveryOutcome::Retry {
            retry_after_secs,
            status_code,
            checkpoint: Some(cp),
            cooldown_credential_group,
            ..
        } => {
            assert_eq!(retry_after_secs, Some(7));
            assert_eq!(status_code, Some(429));
            assert!(cooldown_credential_group);
            assert_eq!(cp, expected_mid_cp);
            cp
        }
        other => panic!("expected Retry(429) on Batch 1, got {other:?}"),
    };

    // Attempt 2: Resume from `retry_checkpoint` (`next_batch_offset = 1`)
    let sink_attempt2 = RecordingCheckpointSink::default();
    let ctx2 = DeliveryContext {
        task: &task,
        entry: &entry_14,
        feed: &feed,
        route: &route,
        route_options: media_opts,
        channel: &channel,
        channel_config: &batch_cfg,
        destination: &destination,
        destination_config: &batch_dest,
        timezone: chrono_tz::UTC,
        checkpoint: Some(retry_checkpoint),
        checkpoint_sink: Some(&sink_attempt2),
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let outcome2 = sender.send(&ctx2).await.expect("attempt 2 resume");
    match outcome2 {
        DeliveryOutcome::Delivered {
            status_code,
            checkpoint:
                Some(DeliveryCheckpoint::Telegram {
                    next_batch_offset,
                    sent_message_ids,
                    degraded_to_compact,
                }),
            ..
        } => {
            assert_eq!(status_code, Some(200));
            assert_eq!(next_batch_offset, 2);
            assert!(!degraded_to_compact);
            let expected_all: Vec<i64> = (1001..=1014).collect();
            assert_eq!(sent_message_ids, expected_all);
        }
        other => panic!("expected Delivered after resume, got {other:?}"),
    }

    // Verify wire calls: Call 0 had img01..img10 + 3-line caption on item 0; Call 2 had ONLY img11..img14!
    let all_reqs = server.received_requests().await.expect("received requests");
    assert_eq!(
        all_reqs.len(),
        3,
        "Batch0(200) + Batch1(429) + ResumedBatch1(200)"
    );

    let req0_json: Value = serde_json::from_slice(&all_reqs[0].body).expect("req0 json");
    assert_eq!(
        req0_json["media"][0]["media"],
        "https://cdn.example.com/gallery/img01.jpg"
    );
    assert_eq!(req0_json["media"][0]["parse_mode"], "HTML");
    assert_eq!(
        req0_json["media"][0]["caption"],
        "Alice Chen\nWelcome to FeedCourier, a pure-Rust delivery gateway\n<a href=\"https://blog.example.com/posts/zero-copy-rust\">Link</a>"
    );
    assert!(req0_json["media"][1].get("caption").is_none());

    let req2_json: Value = serde_json::from_slice(&all_reqs[2].body).expect("req2 json");
    let resumed_media = req2_json["media"].as_array().expect("resumed media");
    assert_eq!(resumed_media.len(), 4);
    assert_eq!(
        resumed_media[0]["media"],
        "https://cdn.example.com/gallery/img11.jpg"
    );
    assert_eq!(
        resumed_media[3]["media"],
        "https://cdn.example.com/gallery/img14.jpg"
    );
    assert!(
        resumed_media[0].get("caption").is_none(),
        "subsequent batches must not repeat the 3-line caption"
    );
}

struct MockMediaFetcher {
    blobs: HashMap<String, FetchedMedia>,
}

#[async_trait]
impl MediaStreamFetcher for MockMediaFetcher {
    async fn fetch_media(
        &self,
        url: &str,
        max_bytes: usize,
        _use_proxy: bool,
    ) -> AppResult<FetchedMedia> {
        let Some(media) = self.blobs.get(url) else {
            return Err(AppError::Upstream(format!("mock 404 for {url}")));
        };
        if media.bytes.len() > max_bytes {
            return Err(AppError::Validation(format!(
                "media {} ({} bytes) exceeds cap ({max_bytes} bytes)",
                url,
                media.bytes.len()
            )));
        }
        Ok(media.clone())
    }
}

struct HotlinkFallbackResponder {
    calls: AtomicUsize,
}

impl Respond for HotlinkFallbackResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let content_type = request
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        if n == 0 {
            assert!(
                content_type.contains("application/json"),
                "first attempt must be URL pass-through JSON, got {content_type}"
            );
            ResponseTemplate::new(400).set_body_json(json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: WEBPAGE_CURL_FAILED"
            }))
        } else {
            assert!(
                content_type.contains("multipart/form-data"),
                "fallback attempt must stream multipart/form-data, got {content_type}"
            );
            let body_lossy = String::from_utf8_lossy(&request.body);
            assert!(
                body_lossy.contains("attach://file0") && body_lossy.contains("attach://file1"),
                "multipart sendMediaGroup must reference attach://file0 and attach://file1:\n{body_lossy}"
            );
            assert!(body_lossy.contains("FAKE_JPEG_DATA_ONE"));
            assert!(body_lossy.contains("FAKE_JPEG_DATA_TWO"));
            assert!(body_lossy.contains("Alice Chen"));
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": [
                    { "message_id": 2001 },
                    { "message_id": 2002 }
                ]
            }))
        }
    }
}

#[tokio::test]
async fn telegram_media_mode_webpage_curl_failed_multipart_fallback_and_10mb_cap_degradation() {
    let feed = sample_feed(7, "Hotlink Protected Feed");
    let media_opts = RouteOptions {
        telegram_mode: TelegramDeliveryMode::MediaMode,
        link_preview: true,
        ..RouteOptions::default()
    };
    let route = sample_route(12, media_opts.clone());
    let task = sample_task(route.id);
    let channel = sample_channel(ChannelKind::Telegram, "{}");
    let destination = sample_destination();

    // 1) URL pass-through fails with `400 WEBPAGE_CURL_FAILED` -> streaming `attach://` multipart upload succeeds!
    {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/botTOK_MP/sendMediaGroup"))
            .respond_with(HotlinkFallbackResponder {
                calls: AtomicUsize::new(0),
            })
            .mount(&server)
            .await;

        let url1 = "https://protected.example.org/img/a.jpg";
        let url2 = "https://protected.example.org/img/b.jpg";
        let mut blobs = HashMap::new();
        blobs.insert(
            url1.to_owned(),
            FetchedMedia {
                bytes: Bytes::from_static(b"FAKE_JPEG_DATA_ONE"),
                content_type: Some("image/jpeg".to_owned()),
                filename: "a.jpg".to_owned(),
            },
        );
        blobs.insert(
            url2.to_owned(),
            FetchedMedia {
                bytes: Bytes::from_static(b"FAKE_JPEG_DATA_TWO"),
                content_type: Some("image/jpeg".to_owned()),
                filename: "b.jpg".to_owned(),
            },
        );

        let sender = TelegramSender::with_media_fetcher(Arc::new(MockMediaFetcher { blobs }))
            .with_ssrf_allowlist(&["127.0.0.1/32"])
            .expect("allowlist");
        let entry = sample_entry(
            "mp-fallback",
            vec![
                MediaAttachment {
                    url: url1.to_owned(),
                    mime_type: Some("image/jpeg".to_owned()),
                    kind: MediaAttachmentKind::Image,
                    length_bytes: None,
                    caption: None,
                    poster_url: None,
                },
                MediaAttachment {
                    url: url2.to_owned(),
                    mime_type: Some("image/jpeg".to_owned()),
                    kind: MediaAttachmentKind::Image,
                    length_bytes: None,
                    caption: None,
                    poster_url: None,
                },
            ],
        );

        let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "TOK_MP".to_owned(),
            api_base_url: Some(server.uri()),
        });
        let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
            chat_id: "-100555".to_owned(),
            message_thread_id: None,
        });

        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: media_opts.clone(),
            channel: &channel,
            channel_config: &cfg,
            destination: &destination,
            destination_config: &dest_cfg,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };

        let outcome = sender.send(&ctx).await.expect("multipart fallback");
        match outcome {
            DeliveryOutcome::Delivered {
                checkpoint:
                    Some(DeliveryCheckpoint::Telegram {
                        next_batch_offset,
                        sent_message_ids,
                        ..
                    }),
                ..
            } => {
                assert_eq!(next_batch_offset, 1);
                assert_eq!(sent_message_ids, vec![2001, 2002]);
            }
            other => panic!("expected Delivered via multipart fallback, got {other:?}"),
        }
    }

    // 2) >10 MiB photo fallback: streaming cap aborts mid-download and gracefully degrades item to text link!
    {
        let media_origin = MockServer::start().await;
        let oversized_photo_bytes = vec![b'X'; MAX_PHOTO_BYTES + 64 * 1024];
        Mock::given(method("GET"))
            .and(path("/huge-photo.jpg"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/jpeg")
                    .set_body_bytes(oversized_photo_bytes),
            )
            .mount(&media_origin)
            .await;

        let tg_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/botTOK_CAP/sendPhoto"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "ok": false,
                "error_code": 400,
                "description": "Bad Request: failed to get HTTP URL content"
            })))
            .mount(&tg_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/botTOK_CAP/sendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "message_id": 909 }
            })))
            .mount(&tg_server)
            .await;

        let fetcher = DefaultMediaStreamFetcher::new().with_allow_private_for_tests(true);
        let sender = TelegramSender::with_media_fetcher(Arc::new(fetcher))
            .with_ssrf_allowlist(&["127.0.0.1/32"])
            .expect("allowlist");

        let huge_url = format!("{}/huge-photo.jpg", media_origin.uri());
        let entry = sample_entry(
            "oversized-photo",
            vec![MediaAttachment {
                url: huge_url.clone(),
                mime_type: Some("image/jpeg".to_owned()),
                kind: MediaAttachmentKind::Image,
                length_bytes: None,
                caption: None,
                poster_url: None,
            }],
        );

        let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "TOK_CAP".to_owned(),
            api_base_url: Some(tg_server.uri()),
        });
        let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
            chat_id: "556677".to_owned(),
            message_thread_id: None,
        });

        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: media_opts.clone(),
            channel: &channel,
            channel_config: &cfg,
            destination: &destination,
            destination_config: &dest_cfg,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };

        let outcome = sender
            .send(&ctx)
            .await
            .expect("oversized photo degradation");
        match outcome {
            DeliveryOutcome::Delivered {
                checkpoint:
                    Some(DeliveryCheckpoint::Telegram {
                        sent_message_ids, ..
                    }),
                ..
            } => {
                assert_eq!(sent_message_ids, vec![909]);
            }
            other => panic!("expected graceful Delivered fallback, got {other:?}"),
        }

        let tg_reqs = tg_server.received_requests().await.expect("tg reqs");
        assert_eq!(
            tg_reqs.len(),
            2,
            "1 sendPhoto URL attempt + 1 degraded sendMessage"
        );
        let degraded_msg: Value = serde_json::from_slice(&tg_reqs[1].body).expect("degraded json");
        let degraded_text = degraded_msg["text"].as_str().expect("text");
        assert!(
            degraded_text.contains(&huge_url),
            "degraded message must include plain link to the oversized photo:\n{degraded_text}"
        );
    }

    // 3) DefaultMediaStreamFetcher SSRF guard blocks non-http(s), loopback, private, and cloud metadata IPs
    {
        let strict_fetcher = DefaultMediaStreamFetcher::new();
        assert!(matches!(
            strict_fetcher
                .fetch_media("file:///etc/passwd", MAX_PHOTO_BYTES, false)
                .await,
            Err(AppError::SsrfBlocked(_))
        ));
        assert!(matches!(
            strict_fetcher
                .fetch_media("http://127.0.0.1:8080/secret.jpg", MAX_PHOTO_BYTES, false)
                .await,
            Err(AppError::SsrfBlocked(_))
        ));
        assert!(matches!(
            strict_fetcher
                .fetch_media(
                    "http://169.254.169.254/latest/meta-data/",
                    MAX_PHOTO_BYTES,
                    false
                )
                .await,
            Err(AppError::SsrfBlocked(_))
        ));

        // Even when loopback is enabled for tests, cloud metadata 169.254.169.254 stays blocked!
        let test_fetcher = DefaultMediaStreamFetcher::new().with_allow_private_for_tests(true);
        assert!(matches!(
            test_fetcher
                .fetch_media(
                    "http://169.254.169.254/latest/meta-data/",
                    MAX_PHOTO_BYTES,
                    false
                )
                .await,
            Err(AppError::SsrfBlocked(_))
        ));
    }

    // 4) 403 Forbidden (bot kicked) -> PermanentFailure
    {
        let kicked_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/botTOK_KICK/sendMessage"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "ok": false,
                "error_code": 403,
                "description": "Forbidden: bot was kicked from the channel chat"
            })))
            .mount(&kicked_server)
            .await;

        let sender = TelegramSender::new()
            .with_ssrf_allowlist(&["127.0.0.1/32"])
            .expect("allowlist");
        let entry = sample_entry("kicked-entry", Vec::new());
        let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "TOK_KICK".to_owned(),
            api_base_url: Some(kicked_server.uri()),
        });
        let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
            chat_id: "@kicked_channel".to_owned(),
            message_thread_id: None,
        });
        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::CompactCard,
                link_preview: true,
                ..RouteOptions::default()
            },
            channel: &channel,
            channel_config: &cfg,
            destination: &destination,
            destination_config: &dest_cfg,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };
        let outcome = sender.send(&ctx).await.expect("403 outcome");
        assert!(matches!(
            outcome,
            DeliveryOutcome::PermanentFailure {
                status_code: Some(403),
                ..
            }
        ));
    }
}

fn build_synthetic_mp4_bytes(
    width: u16,
    height: u16,
    timescale: u32,
    duration: u32,
    rotate_90: bool,
) -> Vec<u8> {
    fn mp4_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(box_type);
        out.extend_from_slice(payload);
        out
    }

    let ftyp = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2mp41");

    let mut mvhd_payload = vec![0u8; 100];
    mvhd_payload[12..16].copy_from_slice(&timescale.to_be_bytes());
    mvhd_payload[16..20].copy_from_slice(&duration.to_be_bytes());
    let mvhd = mp4_box(b"mvhd", &mvhd_payload);

    let mut tkhd_payload = vec![0u8; 84];
    tkhd_payload[3] = 0x07; // flags: track_enabled | track_in_movie | track_in_preview
    if rotate_90 {
        // 90° rotation matrix: a = 0, b = 0x00010000, c = -0x00010000, d = 0
        tkhd_payload[40..44].copy_from_slice(&0i32.to_be_bytes());
        tkhd_payload[44..48].copy_from_slice(&0x0001_0000i32.to_be_bytes());
        tkhd_payload[52..56].copy_from_slice(&(-0x0001_0000i32).to_be_bytes());
        tkhd_payload[56..60].copy_from_slice(&0i32.to_be_bytes());
    } else {
        // Identity matrix: a = 0x00010000, d = 0x00010000
        tkhd_payload[40..44].copy_from_slice(&0x0001_0000i32.to_be_bytes());
        tkhd_payload[56..60].copy_from_slice(&0x0001_0000i32.to_be_bytes());
    }
    tkhd_payload[76..80].copy_from_slice(&(u32::from(width) << 16).to_be_bytes());
    tkhd_payload[80..84].copy_from_slice(&(u32::from(height) << 16).to_be_bytes());
    let tkhd = mp4_box(b"tkhd", &tkhd_payload);

    let trak = mp4_box(b"trak", &tkhd);
    let mut moov_children = Vec::new();
    moov_children.extend_from_slice(&mvhd);
    moov_children.extend_from_slice(&trak);
    let moov = mp4_box(b"moov", &moov_children);

    let mut out = Vec::new();
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out
}

#[tokio::test]
async fn telegram_media_mode_video_streaming_mp4_metadata_and_locale_hyperlinks() {
    // 1) Unit check: `parse_mp4_metadata` extracts width, height, duration, and 90° portrait swap
    let landscape_mp4 = build_synthetic_mp4_bytes(1280, 720, 1000, 15_200, false);
    let meta_landscape = parse_mp4_metadata(&landscape_mp4);
    assert_eq!(meta_landscape.width, Some(1280));
    assert_eq!(meta_landscape.height, Some(720));
    assert_eq!(meta_landscape.duration_secs, Some(15));

    let portrait_mp4 = build_synthetic_mp4_bytes(1920, 1080, 600, 5_400, true);
    let meta_portrait = parse_mp4_metadata(&portrait_mp4);
    assert_eq!(
        meta_portrait.width,
        Some(1080),
        "90° rotation matrix must swap display width/height to portrait"
    );
    assert_eq!(meta_portrait.height, Some(1920));
    assert_eq!(meta_portrait.duration_secs, Some(9));

    // 2) Video attachment skips URL-first mode and uploads directly via multipart with
    //    `supports_streaming=true`, `width`, `height`, `duration`, `video/mp4`, and `.mp4` filename
    //    even when the origin CDN served `application/octet-stream` and `clip.bin`!
    let tg_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOK_VID/sendVideo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 4201 }
        })))
        .mount(&tg_server)
        .await;

    let video_url = "https://cdn.example.org/stream/12345?token=abc";
    let mut blobs = HashMap::new();
    blobs.insert(
        video_url.to_owned(),
        FetchedMedia {
            bytes: Bytes::from(landscape_mp4.clone()),
            content_type: Some("application/octet-stream".to_owned()),
            filename: "12345.bin".to_owned(),
        },
    );

    let sender = TelegramSender::with_media_fetcher(Arc::new(MockMediaFetcher {
        blobs: blobs.clone(),
    }))
    .with_ssrf_allowlist(&["127.0.0.1/32"])
    .expect("allowlist")
    .with_locale(AppLocale::ZhCn);

    let feed = sample_feed(9, "Video Feed");
    let media_opts = RouteOptions {
        telegram_mode: TelegramDeliveryMode::MediaMode,
        link_preview: true,
        ..RouteOptions::default()
    };
    let route = sample_route(21, media_opts.clone());
    let task = sample_task(route.id);
    let channel = sample_channel(ChannelKind::Telegram, "{}");
    let destination = sample_destination();
    let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_VID".to_owned(),
        api_base_url: Some(tg_server.uri()),
    });
    let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100888".to_owned(),
        message_thread_id: None,
    });

    let video_entry = sample_entry(
        "video-entry",
        vec![MediaAttachment {
            url: video_url.to_owned(),
            mime_type: Some("video/quicktime".to_owned()),
            kind: MediaAttachmentKind::Video,
            length_bytes: None,
            caption: None,
            poster_url: None,
        }],
    );

    let ctx = DeliveryContext {
        task: &task,
        entry: &video_entry,
        feed: &feed,
        route: &route,
        route_options: media_opts.clone(),
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let outcome = sender.send(&ctx).await.expect("send video");
    assert!(matches!(outcome, DeliveryOutcome::Delivered { .. }));

    let reqs = tg_server.received_requests().await.expect("video reqs");
    assert_eq!(
        reqs.len(),
        1,
        "Video must skip direct URL mode and perform a single multipart upload"
    );
    let content_type = reqs[0]
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("multipart/form-data"),
        "expected multipart/form-data, got {content_type}"
    );
    let body_str = String::from_utf8_lossy(&reqs[0].body);
    assert!(
        body_str.contains("name=\"supports_streaming\"\r\n\r\ntrue"),
        "missing supports_streaming=true in multipart body:\n{body_str}"
    );
    assert!(
        body_str.contains("name=\"width\"\r\n\r\n1280"),
        "missing width=1280 in multipart body:\n{body_str}"
    );
    assert!(
        body_str.contains("name=\"height\"\r\n\r\n720"),
        "missing height=720 in multipart body:\n{body_str}"
    );
    assert!(
        body_str.contains("name=\"duration\"\r\n\r\n15"),
        "missing duration=15 in multipart body:\n{body_str}"
    );
    assert!(
        body_str.contains("filename=\"12345.mp4\""),
        "filename must be normalized from .bin to .mp4:\n{body_str}"
    );
    assert!(
        body_str.contains("Content-Type: video/mp4"),
        "MIME must be normalized from application/octet-stream to video/mp4:\n{body_str}"
    );
    assert!(
        body_str.contains("<a href=\"https://blog.example.com/posts/zero-copy-rust\">链接</a>"),
        "caption must use Chinese hyperlink label `链接` under AppLocale::ZhCn:\n{body_str}"
    );

    // 3) Extensionless `<enclosure>` classified as `Document` at ingest is promoted to `sendVideo`
    //    via `ftyp` magic-byte sniffing!
    let tg_server_doc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOK_VID/sendVideo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 4202 }
        })))
        .mount(&tg_server_doc)
        .await;

    let doc_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_VID".to_owned(),
        api_base_url: Some(tg_server_doc.uri()),
    });
    let doc_dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100888".to_owned(),
        message_thread_id: None,
    });
    let misclassified_entry = sample_entry(
        "misclassified-doc-video",
        vec![MediaAttachment {
            url: video_url.to_owned(),
            mime_type: Some("application/octet-stream".to_owned()),
            kind: MediaAttachmentKind::Document,
            length_bytes: None,
            caption: None,
            poster_url: None,
        }],
    );
    let doc_ctx = DeliveryContext {
        task: &task,
        entry: &misclassified_entry,
        feed: &feed,
        route: &route,
        route_options: media_opts,
        channel: &channel,
        channel_config: &doc_cfg,
        destination: &destination,
        destination_config: &doc_dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    let doc_outcome = sender
        .send(&doc_ctx)
        .await
        .expect("send promoted doc->video");
    assert!(matches!(doc_outcome, DeliveryOutcome::Delivered { .. }));
    let doc_reqs = tg_server_doc.received_requests().await.expect("doc reqs");
    assert_eq!(doc_reqs.len(), 1);
    assert_eq!(
        doc_reqs[0].url.path(),
        "/botTOK_VID/sendVideo",
        "extensionless Document containing MP4 bytes must be promoted to sendVideo"
    );

    // 4) Chinese CompactCard template (`阅读原文` inline button + clean direct editorial layout)
    let compact_zh = format_compact_card_html_with_locale(&feed, &video_entry, AppLocale::ZhCn);
    assert!(
        compact_zh.contains("<b>Zero-Copy Streaming Gateways in Rust</b>")
            && !compact_zh.contains("<blockquote")
            && compact_zh.contains("<i>Video Feed · Alice Chen · "),
        "CompactCard under ZhCn must render clean direct body + bottom metadata without blockquote: {compact_zh}"
    );
    let markup_zh = build_compact_card_reply_markup(
        &video_entry,
        AppLocale::ZhCn,
        &feedcourier::plugins::RenderOverrides::default(),
    )
    .expect("inline button markup");
    assert_eq!(markup_zh["inline_keyboard"][0][0]["text"], "阅读原文");
    assert_eq!(
        markup_zh["inline_keyboard"][0][0]["url"],
        "https://blog.example.com/posts/zero-copy-rust"
    );
}

// =============================================================================
// 3. v0.2.0 Tests: SMTP Responsive HTML + Route Timezone & Telegram Rich Layout
// =============================================================================

#[test]
fn smtp_responsive_image_table_pre_rewriting_and_route_timezone() {
    let smtp_cfg = SmtpChannelConfig {
        host: "smtp.verified.example.com".to_owned(),
        port: 587,
        username: None,
        password: None,
        security: SmtpSecurity::StartTls,
        from_address: "alerts@verified.example.com".to_owned(),
        sender_identity: None,
    };
    let smtp_dest = SmtpDestinationConfig {
        to_addresses: vec!["reader@example.org".to_owned()],
        reply_to: None,
    };
    let feed = sample_feed(7, "Visual Tech Weekly");
    let mut entry = sample_entry("smtp-responsive-tz", Vec::new());
    // 2026-01-15 00:30:00 UTC -> Asia/Shanghai = 2026-01-15 08:30 (UTC+08:00),
    // America/Los_Angeles = 2026-01-14 16:30 (UTC-08:00).
    entry.published_at = Some(1_768_437_000);
    entry.content_html = Some(
        r#"<p>Lead paragraph.</p>
<figure><img src="https://cdn.example.com/hero.jpg" width="1200" height="630" alt="Hero"><figcaption>Hero caption</figcaption></figure>
<p><img src="https://cdn.example.com/no-width.png" alt="Auto"></p>
<p><img src="https://cdn.example.com/icon.png" width="120" height="80" alt="Small"></p>
<table><tr><td>Col A</td><td>Col B</td></tr></table>
<pre><code>fn main() { println!("hello"); }</code></pre>"#
            .to_owned(),
    );

    let shanghai: chrono_tz::Tz = "Asia/Shanghai".parse().unwrap();
    let built_cn = SmtpSender::build_entry_email_with_options(
        &smtp_cfg,
        &smtp_dest,
        &feed,
        &entry,
        4,
        None,
        AppLocale::ZhCn,
        shanghai,
    )
    .expect("build shanghai email");

    // 1. `<head><style>` fallback + inline responsive image clamping + height stripping.
    assert!(built_cn.html_body.contains("<style type=\"text/css\">"));
    assert!(
        built_cn.html_body.contains("max-width:100%") && built_cn.html_body.contains("height:auto"),
        "images must carry inline responsive CSS:\n{}",
        built_cn.html_body
    );
    assert!(
        !built_cn.html_body.contains("height=\"630\"")
            && !built_cn.html_body.contains("height=\"80\""),
        "fixed height attributes must be stripped to preserve aspect ratio:\n{}",
        built_cn.html_body
    );
    assert!(
        built_cn.html_body.contains("width=\"592\""),
        "oversized/missing image widths must be clamped to 592px inner card width:\n{}",
        built_cn.html_body
    );
    assert!(
        built_cn.html_body.contains("width=\"120\""),
        "small inline images (<592px) must preserve their original width:\n{}",
        built_cn.html_body
    );
    assert!(
        built_cn.html_body.contains(
            "<div style=\"max-width:100%;overflow-x:auto;-webkit-overflow-scrolling:touch;"
        ),
        "tables must be wrapped in horizontally scrollable container:\n{}",
        built_cn.html_body
    );
    assert!(
        built_cn.html_body.contains("<figure style="),
        "figure must receive clean responsive margin/width styles"
    );
    assert!(
        built_cn.html_body.contains("<figcaption style="),
        "figcaption must be styled"
    );
    assert!(
        built_cn.html_body.contains("<pre style="),
        "pre blocks must receive overflow/wrap styles"
    );

    // 2. Localized route timezone timestamp in metadata line (NOT hardcoded UTC!).
    assert!(
        built_cn.html_body.contains("2026-01-15 08:30 (UTC+08:00)"),
        "expected Asia/Shanghai timestamp in email HTML:\n{}",
        built_cn.html_body
    );
    assert!(built_cn.plain_body.contains("2026-01-15 08:30 (UTC+08:00)"));

    let la: chrono_tz::Tz = "America/Los_Angeles".parse().unwrap();
    let built_la = SmtpSender::build_entry_email_with_options(
        &smtp_cfg,
        &smtp_dest,
        &feed,
        &entry,
        4,
        None,
        AppLocale::En,
        la,
    )
    .expect("build LA email");
    assert!(
        built_la.html_body.contains("2026-01-14 16:30 (UTC-08:00)"),
        "expected America/Los_Angeles timestamp in email HTML:\n{}",
        built_la.html_body
    );
}

#[tokio::test]
async fn telegram_rich_v020_typography_heading_offset_collage_slideshow_and_get_chat_name() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/botTOK_RICH2/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "id": 77, "is_bot": true, "username": "rich_test_bot" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/botTOK_RICH2/sendRichMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 601 }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/botTOK_RICH2/getChat"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            match body["chat_id"].as_str().unwrap_or("") {
                "-1001" => ResponseTemplate::new(200).set_body_json(json!({
                    "ok": true,
                    "result": { "id": -1001, "type": "channel", "title": "Rust Digest Channel" }
                })),
                "-1002" => ResponseTemplate::new(200).set_body_json(json!({
                    "ok": true,
                    "result": { "id": -1002, "type": "channel", "username": "rust_digest" }
                })),
                _ => ResponseTemplate::new(200).set_body_json(json!({
                    "ok": true,
                    "result": { "id": 42, "type": "private", "first_name": "Alice", "last_name": "Chen" }
                })),
            }
        })
        .mount(&server)
        .await;

    let sender = TelegramSender::new()
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");
    let cfg = TelegramChannelConfig {
        bot_token: "TOK_RICH2".to_owned(),
        api_base_url: Some(server.uri()),
    };

    // 1. Verify `get_chat_name` auto-naming priority (`title` -> `@username` -> `first_name last_name`).
    assert_eq!(
        sender
            .get_chat_name(&cfg, "-1001", false)
            .await
            .unwrap()
            .as_deref(),
        Some("Rust Digest Channel")
    );
    assert_eq!(
        sender
            .get_chat_name(&cfg, "-1002", false)
            .await
            .unwrap()
            .as_deref(),
        Some("@rust_digest")
    );
    assert_eq!(
        sender
            .get_chat_name(&cfg, "42", false)
            .await
            .unwrap()
            .as_deref(),
        Some("Alice Chen")
    );

    // 2. Verify Rich Message typography: plain foreground <h4> title, native <footer> with route timezone,
    //    <hr/> divider, body heading_offset=4 (h1->h5, h2+->h6), 3 imgs -> <tg-collage>, 11 imgs -> <tg-slideshow>.
    let mut body_html = String::from("<h1>Section One</h1><h2>Subsection</h2><p>Intro text.</p>");
    for i in 1..=3 {
        body_html.push_str(&format!("<img src=\"https://cdn.example.com/c{i}.jpg\">"));
    }
    body_html.push_str("<p>Gallery break.</p>");
    for i in 1..=11 {
        body_html.push_str(&format!("<img src=\"https://cdn.example.com/s{i}.jpg\">"));
    }

    let feed = sample_feed(7, "Visual Digest");
    let mut entry = sample_entry("tg-v020-rich", Vec::new());
    entry.published_at = Some(1_768_437_000); // 2026-01-15 08:30 (UTC+08:00)
    entry.content_html = Some(body_html);

    let channel = sample_channel(
        ChannelKind::Telegram,
        r#"{"supports_rich_message":true,"bot_username":"fc_bot"}"#,
    );
    let destination = sample_destination();
    let route_opts = RouteOptions {
        telegram_mode: TelegramDeliveryMode::RichMessage,
        ..RouteOptions::default()
    };
    let route = sample_route(33, route_opts.clone());
    let task = sample_task(route.id);
    let ch_cfg = ChannelConfig::Telegram(cfg);
    let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-1001".to_owned(),
        message_thread_id: None,
    });
    let shanghai: chrono_tz::Tz = "Asia/Shanghai".parse().unwrap();

    let ctx = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: route_opts,
        channel: &channel,
        channel_config: &ch_cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: shanghai,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let outcome = sender.send(&ctx).await.expect("sendRichMessage v0.2.0");
    assert!(matches!(outcome, DeliveryOutcome::Delivered { .. }));

    let reqs = server.received_requests().await.expect("reqs");
    let rich_req = reqs
        .iter()
        .find(|r| r.url.path().ends_with("/sendRichMessage"))
        .expect("sendRichMessage request");
    let payload: Value = serde_json::from_slice(&rich_req.body).expect("json");
    let rich_html = payload["rich_message"]["html"].as_str().expect("html");

    assert!(
        rich_html.contains("<h4>Zero-Copy Streaming Gateways in Rust</h4>"),
        "article title must use plain foreground <h4> without hyperlink blue:\n{rich_html}"
    );
    assert!(
        !rich_html.contains("<h1>") && !rich_html.contains("<h2>") && !rich_html.contains("<h3>"),
        "article title and body must not emit oversized <h1>, <h2>, or <h3>:\n{rich_html}"
    );
    assert!(
        rich_html.contains("<footer>Visual Digest · Alice Chen · 2026-01-15 08:30</footer>"),
        "metadata + compact localized route timestamp must live inside native <footer>:\n{rich_html}"
    );
    assert!(
        rich_html.contains("<hr/>"),
        "divider must separate header and body:\n{rich_html}"
    );
    assert!(
        rich_html.contains("<h5>Section One</h5>") && rich_html.contains("<h6>Subsection</h6>"),
        "body headings must shift by heading_offset=4 (h1->h5, h2+->h6):\n{rich_html}"
    );
    assert!(
        rich_html.contains("<tg-collage>") && rich_html.contains("</tg-collage>"),
        "3 consecutive images must group into <tg-collage>:\n{rich_html}"
    );
    assert!(
        rich_html.contains("<tg-slideshow>") && rich_html.contains("</tg-slideshow>"),
        "11 consecutive images must group into <tg-slideshow>:\n{rich_html}"
    );

    // 3. Verify `send_test` rich connectivity message uses <h3> instead of oversized <h2>.
    let test_msg = sender
        .send_test(&ch_cfg, &dest_cfg, false)
        .await
        .expect("send_test rich message");
    assert!(test_msg.contains("@rich_test_bot"));
    let reqs_after = server.received_requests().await.expect("reqs_after");
    let test_rich_req = reqs_after
        .iter()
        .rev()
        .find(|r| r.url.path().ends_with("/sendRichMessage"))
        .expect("send_test sendRichMessage request");
    let test_payload: Value = serde_json::from_slice(&test_rich_req.body).expect("test json");
    let test_rich_html = test_payload["rich_message"]["html"]
        .as_str()
        .expect("test html");
    assert!(
        test_rich_html.contains("<h3>FeedCourier Connected</h3>"),
        "connectivity test rich message must use <h3> heading:\n{test_rich_html}"
    );
    assert!(
        !test_rich_html.contains("<h2>"),
        "connectivity test rich message must not use oversized <h2>:\n{test_rich_html}"
    );
}

#[test]
fn telegram_v030_compact_card_editorial_layout_expandable_and_auto_entity_suppression() {
    let feed = sample_feed(42, "OVH Nexus Changelog");
    let la: chrono_tz::Tz = "America/Los_Angeles".parse().unwrap();
    let overrides = feedcourier::plugins::RenderOverrides::default();

    // 1. Auto-entity suppression neutralizes `/cmd`, `@pkg`, and multi-dot code/doc filenames
    //    while keeping real `https://` URLs and email addresses untouched.
    let raw = "Firewall (/ip/{ip}/firewall) & (/vps), docs/README.fr.md, README.zh-CN.md, @astrojs/starlight, server/internal/sku.go, see (https://ovh-nexus.ellery.me) or mail alice@example.com.";
    let suppressed = suppress_telegram_auto_entities(raw);
    assert!(suppressed.contains("/\u{200C}firewall"), "{suppressed}");
    assert!(suppressed.contains("/\u{200C}vps"), "{suppressed}");
    assert!(
        suppressed.contains("README.\u{200C}fr.\u{200C}md"),
        "multi-dot filenames must break every dot so .fr is not linked: {suppressed}"
    );
    assert!(
        suppressed.contains("README.\u{200C}zh-CN.\u{200C}md"),
        "{suppressed}"
    );
    assert!(
        suppressed.contains("@\u{200C}astrojs/\u{200C}starlight"),
        "{suppressed}"
    );
    assert!(suppressed.contains("sku.\u{200C}go"), "{suppressed}");
    assert!(
        suppressed.contains("(https://ovh-nexus.ellery.me)"),
        "real https URL must remain verbatim: {suppressed}"
    );
    assert!(
        suppressed.contains("alice@example.com"),
        "email address must not trigger @mention suppression: {suppressed}"
    );

    // 2. Short summary renders directly without outer blockquote, with compact route timezone footer.
    let mut short_entry = sample_entry("compact-short", Vec::new());
    short_entry.author = None;
    short_entry.published_at = Some(1_768_437_000); // 2026-01-14 16:30 America/Los_Angeles
    short_entry.content_html = None;
    short_entry.summary_text =
        Some("Added firewall (/ip/{ip}/firewall) and README.md guide.".to_owned());
    let short_html =
        format_compact_card_html_with_options(&feed, &short_entry, AppLocale::En, la, &overrides);
    assert!(
        short_html.starts_with("<b>Zero-Copy Streaming Gateways in Rust</b>\n\nAdded firewall")
    );
    assert!(!short_html.contains("<blockquote"));
    assert!(short_html.contains("README.\u{200C}md"));
    assert!(
        short_html.ends_with("\n\n<i>OVH Nexus Changelog · 2026-01-14 16:30</i>"),
        "expected compact LA timestamp in bottom footer: {short_html}"
    );

    // 3. Long summary (> 500 cap) truncates cleanly on word boundary without blockquote.
    let mut long_entry = short_entry.clone();
    long_entry.summary_text = Some(
        "Dedicated server monitoring and infrastructure automation improvements across clusters. "
            .repeat(20),
    );
    let long_html =
        format_compact_card_html_with_options(&feed, &long_entry, AppLocale::En, la, &overrides);
    assert!(!long_html.contains("<blockquote"));
    assert!(long_html.contains("…\n\n<i>"));
    // Verify clean word boundary: token immediately before `…` should not cut mid-word
    let before_ell = long_html
        .split("…\n\n<i>")
        .next()
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap();
    assert!(
        [
            "Dedicated",
            "server",
            "monitoring",
            "and",
            "infrastructure",
            "automation",
            "improvements",
            "across",
            "clusters."
        ]
        .contains(&before_ell),
        "expected clean whole-word boundary before ellipsis, got '{before_ell}'"
    );

    // 4. Duplicate summary equal to title omits redundant body completely.
    let mut dup_entry = short_entry.clone();
    dup_entry.summary_text = dup_entry.title.clone();
    let dup_html =
        format_compact_card_html_with_options(&feed, &dup_entry, AppLocale::En, la, &overrides);
    assert_eq!(
        dup_html,
        "<b>Zero-Copy Streaming Gateways in Rust</b>\n\n<i>OVH Nexus Changelog · 2026-01-14 16:30</i>",
        "duplicate summary matching title must render header + footer only: {dup_html}"
    );

    // 5. No canonical URL yields None reply_markup.
    let mut no_url_entry = short_entry;
    no_url_entry.canonical_url = None;
    assert!(build_compact_card_reply_markup(&no_url_entry, AppLocale::En, &overrides).is_none());
}

#[tokio::test]
async fn telegram_ssrf_guard_blocks_loopback_metadata_redirects_and_invalid_base_urls() {
    // 1. `ChannelConfig::Telegram.validate()` rejects invalid schemes, userinfo, query, and fragment.
    for bad_base in [
        "ftp://bot.example.com",
        "http://user:pass@bot.example.com",
        "https://bot.example.com?token=1",
        "https://bot.example.com#frag",
        "not-a-url",
    ] {
        let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "123:tok".to_owned(),
            api_base_url: Some(bad_base.to_owned()),
        });
        assert!(
            cfg.validate().is_err(),
            "invalid api_base_url '{bad_base}' must fail validation"
        );
    }

    // 2. Default strict `TelegramSender` blocks loopback (127.0.0.1) and cloud metadata (169.254.169.254).
    let local_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/botTOK/getMe"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&local_server)
        .await;

    let strict_sender = TelegramSender::new();
    let loopback_cfg = TelegramChannelConfig {
        bot_token: "TOK".to_owned(),
        api_base_url: Some(local_server.uri()),
    };
    assert!(matches!(
        strict_sender.probe_capabilities(&loopback_cfg, false).await,
        Err(AppError::SsrfBlocked(_))
    ));
    assert!(matches!(
        strict_sender
            .get_chat_name(&loopback_cfg, "-1001", false)
            .await,
        Err(AppError::SsrfBlocked(_))
    ));

    let metadata_cfg = TelegramChannelConfig {
        bot_token: "TOK".to_owned(),
        api_base_url: Some("http://169.254.169.254".to_owned()),
    };
    assert!(matches!(
        strict_sender.probe_capabilities(&metadata_cfg, false).await,
        Err(AppError::SsrfBlocked(_))
    ));

    // 3. Even when loopback is allowlisted, Bot API 302 redirects are NEVER followed and return SsrfBlocked.
    let redirect_server = MockServer::start().await;
    let target_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/stolen"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&target_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/botTOK_REDIR/getMe"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/stolen", target_server.uri())),
        )
        .mount(&redirect_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botTOK_REDIR/sendMessage"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/stolen", target_server.uri())),
        )
        .mount(&redirect_server)
        .await;

    let allowed_sender = TelegramSender::new()
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");
    let redir_cfg = TelegramChannelConfig {
        bot_token: "TOK_REDIR".to_owned(),
        api_base_url: Some(redirect_server.uri()),
    };
    assert!(matches!(
        allowed_sender.probe_capabilities(&redir_cfg, false).await,
        Err(AppError::SsrfBlocked(_))
    ));

    let feed = sample_feed(1, "Feed");
    let entry = sample_entry("redir-send", Vec::new());
    let channel = sample_channel(ChannelKind::Telegram, "{}");
    let destination = sample_destination();
    let route_opts = RouteOptions {
        telegram_mode: TelegramDeliveryMode::CompactCard,
        ..RouteOptions::default()
    };
    let route = sample_route(1, route_opts.clone());
    let task = sample_task(route.id);
    let ch_cfg = ChannelConfig::Telegram(redir_cfg);
    let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "123".to_owned(),
        message_thread_id: None,
    });
    let ctx = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: route_opts,
        channel: &channel,
        channel_config: &ch_cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    assert!(matches!(
        allowed_sender.send(&ctx).await,
        Err(AppError::SsrfBlocked(_))
    ));
}

#[test]
fn html_entity_no_double_escaping_and_smtp_percentage_width_preserved() {
    // 1. HTML sanitizer must decode full HTML5 named entities (`&euro;`, `&mdash;`, `&copy;`)
    //    before re-escaping attributes (never `&amp;amp;` or `&amp;#39;`).
    let raw_html = r#"<p>Price: 49&euro; &mdash; &copy; 2026</p><p><img src="https://cdn.example.com/pic.jpg?a=1&amp;b=2" alt="Tom&#39;s R&amp;D &quot;Lab&quot; &euro;" width="50%"><img src="https://cdn.example.com/third.jpg" width="33.3%"></p>"#;
    let base_url = url::Url::parse("https://cdn.example.com").expect("valid base url");
    let cleaned = feedcourier::ingest::html::sanitize_and_extract_html(raw_html, Some(&base_url));
    assert!(
        !cleaned.content_html.contains("&amp;amp;")
            && !cleaned.content_html.contains("&amp;#39;")
            && !cleaned.content_html.contains("&amp;quot;")
            && !cleaned.content_html.contains("&amp;euro;"),
        "sanitized HTML must not double-escape entities: {}",
        cleaned.content_html
    );
    assert!(
        cleaned.content_html.contains('€')
            && cleaned.content_html.contains('—')
            && cleaned.content_html.contains('©'),
        "R2-08: full HTML5 named entities must decode cleanly: {}",
        cleaned.content_html
    );
    assert!(
        cleaned
            .content_html
            .contains("src=\"https://cdn.example.com/pic.jpg?a=1&amp;b=2\""),
        "URL query ampersands must remain single-escaped: {}",
        cleaned.content_html
    );

    // 2. SMTP responsive image rewriter preserves integer AND fractional percentage widths in
    //    inline CSS (`width:50%`, `width:33.3%`) while emitting `592px`-scaled integer pixel HTML
    //    `width` attributes (`296`, `197`) for HTML5 & Outlook compliance.
    let smtp_cfg = SmtpChannelConfig {
        host: "smtp.verified.example.com".to_owned(),
        port: 587,
        username: None,
        password: None,
        security: SmtpSecurity::StartTls,
        from_address: "alerts@verified.example.com".to_owned(),
        sender_identity: None,
    };
    let smtp_dest = SmtpDestinationConfig {
        to_addresses: vec!["reader@example.org".to_owned()],
        reply_to: None,
    };
    let feed = sample_feed(7, "Design Notes");
    let mut entry = sample_entry("smtp-percent-width", Vec::new());
    entry.content_html = Some(cleaned.content_html);

    let built = SmtpSender::build_entry_email(&smtp_cfg, &smtp_dest, &feed, &entry, 1, None)
        .expect("build email");
    assert!(
        built.html_body.contains("width=\"296\"") && built.html_body.contains("width:50%;"),
        "50% image must emit 592px-scaled integer width=296 + CSS width:50%:\n{}",
        built.html_body
    );
    assert!(
        built.html_body.contains("width=\"197\"") && built.html_body.contains("width:33.3%;"),
        "33.3% image must emit 592px-scaled integer width=197 + CSS width:33.3%:\n{}",
        built.html_body
    );
    assert!(
        !built.html_body.contains("width=\"592\""),
        "percentage widths must not be overwritten with 592px:\n{}",
        built.html_body
    );
    assert!(
        !built.html_body.contains("&amp;amp;") && !built.html_body.contains("&amp;#39;"),
        "email HTML must not double-escape entities:\n{}",
        built.html_body
    );
}

#[tokio::test]
async fn telegram_proxied_client_allows_local_proxy_host_while_blocking_ssrf_target() {
    // Spawn a minimal local HTTP forward-proxy listener on loopback (NOT in SSRF allowlist!).
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local mock HTTP proxy");
    let proxy_port = listener.local_addr().expect("proxy addr").port();

    let proxy_handle = tokio::spawn(async move {
        // Handle 2 sequential requests from `probe_capabilities`: `getMe` + `sendRichMessage`.
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(&mut stream);
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length: usize = 0;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap_or(0);
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse::<usize>().unwrap_or(0);
                }
            }
            if content_length > 0 {
                let mut body = vec![0u8; content_length];
                let _ = tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body).await;
            }

            let (status_line, json_body) = if request_line.contains("/getMe") {
                (
                    "HTTP/1.1 200 OK",
                    r#"{"ok":true,"result":{"id":77,"is_bot":true,"first_name":"ProxyBot","username":"proxy_ok_bot"}}"#,
                )
            } else {
                (
                    "HTTP/1.1 400 Bad Request",
                    r#"{"ok":false,"error_code":400,"description":"Bad Request: chat_id is empty"}"#,
                )
            };
            let response = format!(
                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                json_body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    // Strict default SSRF policy (NO loopback allowlist!) + local `http://localhost:<port>` proxy.
    // Prior to R2-01, attaching `self.ssrf_resolver` to the proxied client blocked `localhost`
    // with `403 ssrf_blocked`.
    let sender = TelegramSender::with_proxy_and_fetcher(
        Some(format!("http://localhost:{proxy_port}")),
        Arc::new(DefaultMediaStreamFetcher::new()),
    );

    // 1. Public-looking target URL succeeds through the local proxy without tripping SSRF.
    let public_cfg = TelegramChannelConfig {
        bot_token: "PROXY_TOK".to_owned(),
        api_base_url: Some("http://tg-upstream.example.com".to_owned()),
    };
    let caps = sender
        .probe_capabilities(&public_cfg, true)
        .await
        .expect("proxied Telegram Bot API request via local proxy hostname must succeed");
    assert!(caps.supports_rich_message);
    assert_eq!(caps.bot_username.as_deref(), Some("proxy_ok_bot"));

    // 2. Private/loopback & metadata target URLs are STILL rejected with `AppError::SsrfBlocked`
    //    even when routing through a proxy.
    for blocked_base in ["http://127.0.0.1:9999", "http://169.254.169.254"] {
        let blocked_cfg = TelegramChannelConfig {
            bot_token: "PROXY_TOK".to_owned(),
            api_base_url: Some(blocked_base.to_owned()),
        };
        assert!(
            matches!(
                sender.probe_capabilities(&blocked_cfg, true).await,
                Err(AppError::SsrfBlocked(_))
            ),
            "proxied Telegram target '{blocked_base}' must still be blocked by SSRF policy"
        );
    }

    // 3. `socks4a://` proxy scheme is accepted as a remote-DNS proxy (and still blocks private targets).
    let socks4a_sender = TelegramSender::with_proxy_and_fetcher(
        Some("socks4a://127.0.0.1:1080".to_owned()),
        Arc::new(DefaultMediaStreamFetcher::new()),
    );
    let blocked_socks4a_cfg = TelegramChannelConfig {
        bot_token: "PROXY_TOK".to_owned(),
        api_base_url: Some("http://127.0.0.1:9999".to_owned()),
    };
    assert!(matches!(
        socks4a_sender
            .probe_capabilities(&blocked_socks4a_cfg, true)
            .await,
        Err(AppError::SsrfBlocked(_))
    ));

    let _ = proxy_handle.await;
}

#[tokio::test]
async fn qa07_and_qa09_telegram_entities_budget_zwj_fallback_and_smtp_percent_edge_cases() {
    use feedcourier::channels::smtp::rewrite_body_html_for_email;
    use feedcourier::channels::telegram::{
        format_compact_card_html, suppress_telegram_auto_entities,
    };

    // 1. QA-07: `suppress_telegram_auto_entities` preserves inline CJK/Markdown URLs, emails, and
    //    bare domains like `notion.so`, while still neutralizing `/cmd`, `@handle`, and code filenames.
    let sample = "详见https://example.com/docs/v1 链接：https://a.com/x。 [原文](https://example.com/a/b) 联系 alice@corp.it 与 notion.so，查看 README.fr.md、sku.go、libssl.so、/firewall 和 @astrojs/starlight";
    let suppressed = suppress_telegram_auto_entities(sample);
    assert!(
        suppressed.contains("详见https://example.com/docs/v1"),
        "CJK-prefixed URL must stay intact: {suppressed}"
    );
    assert!(
        suppressed.contains("链接：https://a.com/x。"),
        "URL followed by CJK punctuation must stay intact: {suppressed}"
    );
    assert!(
        suppressed.contains("[原文](https://example.com/a/b)"),
        "Markdown-wrapped URL must stay intact: {suppressed}"
    );
    assert!(
        suppressed.contains("alice@corp.it"),
        "email with ccTLD `.it` must stay intact: {suppressed}"
    );
    assert!(
        suppressed.contains("notion.so"),
        "bare website domain `notion.so` must not be broken: {suppressed}"
    );
    assert!(suppressed.contains("README.\u{200C}fr.\u{200C}md"));
    assert!(suppressed.contains("sku.\u{200C}go"));
    assert!(suppressed.contains("libssl.\u{200C}so"));
    assert!(suppressed.contains("/\u{200C}firewall"));
    assert!(suppressed.contains("@\u{200C}astrojs/\u{200C}starlight"));

    // 2. QA-07: High-density `&` / `<` characters in title + summary shrink budget smoothly
    //    without zeroing out the entire digest summary.
    let feed = sample_feed(9, "Entity Stress");
    let mut dense_entry = sample_entry("qa07-dense", Vec::new());
    dense_entry.content_html = None;
    dense_entry.title = Some("&".repeat(280));
    dense_entry.summary_text = Some("&<".repeat(450));
    let compact = format_compact_card_html(&feed, &dense_entry);
    assert!(
        compact.encode_utf16().count() <= 4096,
        "compact card must stay <= 4096 UTF-16 units (got {})",
        compact.encode_utf16().count()
    );
    assert!(
        compact.contains("&amp;&lt;"),
        "high-density escaped summary must shrink smoothly instead of dropping the body:\n{compact}"
    );

    // 3. QA-07: ZWJ compound emoji truncation never splits mid-grapheme cluster.
    let mut zwj_entry = sample_entry("qa07-zwj", Vec::new());
    let family = "👨‍👩‍👧‍👦"; // 11 UTF-16 units per grapheme
    zwj_entry.title = Some(family.repeat(35)); // 385 UTF-16 units -> truncated to <= 300
    let zwj_card = format_compact_card_html(&feed, &zwj_entry);
    let title_part = zwj_card
        .strip_prefix("<b>")
        .and_then(|s| s.split("</b>").next())
        .expect("bold title");
    let stripped_title = title_part.trim_end_matches('…');
    assert!(!stripped_title.is_empty());
    assert!(
        !stripped_title.ends_with('\u{200D}'),
        "truncation must never leave a dangling ZWJ: {title_part:?}"
    );
    assert_eq!(
        stripped_title.len() % family.len(),
        0,
        "truncated ZWJ emoji sequence must preserve whole grapheme clusters: {title_part:?}"
    );

    // 4. QA-07: `sendRichMessage` 400 content error falls back once to `CompactCard` WITHOUT
    //    permanently flipping `supports_rich_message = false`.
    let mock_tg = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOK_QA07/sendRichMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: RICH_MESSAGE_ENTITIES_TOO_DEEP"
        })))
        .expect(1)
        .mount(&mock_tg)
        .await;
    Mock::given(method("POST"))
        .and(path("/botTOK_QA07/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 7007 }
        })))
        .expect(1)
        .mount(&mock_tg)
        .await;

    let tg_sender = TelegramSender::with_media_fetcher(Arc::new(DefaultMediaStreamFetcher::new()))
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .unwrap();
    let tg_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_QA07".to_owned(),
        api_base_url: Some(mock_tg.uri()),
    });
    let tg_dest = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100777".to_owned(),
        message_thread_id: None,
    });
    let tg_ch = sample_channel(
        ChannelKind::Telegram,
        &json!({ "supports_rich_message": true }).to_string(),
    );
    let dest_row = sample_destination();
    let opts = RouteOptions {
        telegram_mode: TelegramDeliveryMode::RichMessage,
        ..RouteOptions::default()
    };
    let route = sample_route(77, opts.clone());
    let task = sample_task(77);
    let entry = sample_entry("qa07-rich-400", Vec::new());
    let ctx = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: opts,
        channel: &tg_ch,
        channel_config: &tg_cfg,
        destination: &dest_row,
        destination_config: &tg_dest,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    match tg_sender.send(&ctx).await.expect("fallback delivery") {
        DeliveryOutcome::Delivered {
            updated_capabilities,
            checkpoint:
                Some(DeliveryCheckpoint::Telegram {
                    degraded_to_compact,
                    sent_message_ids,
                    ..
                }),
            ..
        } => {
            assert!(degraded_to_compact);
            assert_eq!(sent_message_ids, vec![7007]);
            assert!(
                updated_capabilities.is_none(),
                "content 400 fallback must NOT permanently disable supports_rich_message"
            );
        }
        other => panic!("expected one-shot compact_card fallback Delivered, got {other:?}"),
    }

    // 5. QA-09: SMTP percentage image width edge cases (`0%`, `0.004%`, `33.3%`).
    let edge_html = r#"<img src="https://cdn.example.com/a.png" width="0%"><img src="https://cdn.example.com/b.png" width="0.004%"><img src="https://cdn.example.com/c.png" width="33.3%">"#;
    let rewritten = rewrite_body_html_for_email(edge_html);
    assert!(
        rewritten.contains(r#"src="https://cdn.example.com/a.png" width="0" style="display:block;max-width:100%;width:0;"#),
        "0% image must remain 0 without stretching to 592px:\n{rewritten}"
    );
    assert!(
        rewritten.contains(r#"src="https://cdn.example.com/b.png" width="6" style="display:block;max-width:100%;width:1%;"#),
        "0.004% positive image must clamp up to 1% (width=6), never 0%:\n{rewritten}"
    );
    assert!(
        rewritten.contains(r#"src="https://cdn.example.com/c.png" width="197" style="display:block;max-width:100%;width:33.3%;"#),
        "33.3% image must emit integer width=197 and exact CSS width:33.3%:\n{rewritten}"
    );
}

#[tokio::test]
async fn round2_qa_regressions_rg03_tg_urls_and_smtp_fractional_px() {
    use feedcourier::channels::smtp::rewrite_body_html_for_email;
    use feedcourier::channels::telegram::suppress_telegram_auto_entities;

    // 1. RG-03: `sendRichMessage` returning `400 Bad Request: message thread not found` or
    //    `400 Bad Request: CHAT_NOT_FOUND` MUST return `PermanentFailure` without degrading to
    //    `sendMessage` or mutating `supports_rich_message`!
    for (idx, err_desc) in [
        "Bad Request: message thread not found",
        "Bad Request: CHAT_NOT_FOUND",
        "Bad Request: PEER_ID_INVALID",
    ]
    .into_iter()
    .enumerate()
    {
        let mock_tg = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/botTOK_RG03/sendRichMessage"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "ok": false,
                "error_code": 400,
                "description": err_desc
            })))
            .expect(1)
            .mount(&mock_tg)
            .await;
        Mock::given(method("POST"))
            .and(path("/botTOK_RG03/sendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "message_id": 999 }
            })))
            .expect(0)
            .mount(&mock_tg)
            .await;

        let tg_sender =
            TelegramSender::with_media_fetcher(Arc::new(DefaultMediaStreamFetcher::new()))
                .with_ssrf_allowlist(&["127.0.0.1/32"])
                .unwrap();
        let tg_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "TOK_RG03".to_owned(),
            api_base_url: Some(mock_tg.uri()),
        });
        let tg_dest = DestinationConfig::Telegram(TelegramDestinationConfig {
            chat_id: "-100999".to_owned(),
            message_thread_id: Some(42),
        });
        let tg_ch = sample_channel(
            ChannelKind::Telegram,
            &json!({ "supports_rich_message": true }).to_string(),
        );
        let dest_row = sample_destination();
        let opts = RouteOptions {
            telegram_mode: TelegramDeliveryMode::RichMessage,
            ..RouteOptions::default()
        };
        let route = sample_route(80 + idx as i64, opts.clone());
        let task = sample_task(80 + idx as i64);
        let feed = sample_feed(80, "RG03 Feed");
        let entry = sample_entry(&format!("rg03-{idx}"), Vec::new());
        let ctx = DeliveryContext {
            task: &task,
            entry: &entry,
            feed: &feed,
            route: &route,
            route_options: opts,
            channel: &tg_ch,
            channel_config: &tg_cfg,
            destination: &dest_row,
            destination_config: &tg_dest,
            timezone: chrono_tz::UTC,
            checkpoint: None,
            checkpoint_sink: None,
            overrides: Default::default(),
            smtp_delivery: None,
        };
        match tg_sender.send(&ctx).await.expect("outcome") {
            DeliveryOutcome::PermanentFailure { status_code, .. } => {
                assert_eq!(status_code, Some(400));
            }
            other => panic!(
                "expected PermanentFailure without sendMessage fallback for '{err_desc}', got {other:?}"
            ),
        }
    }

    // 2. P2 Telegram URL scanner: balanced parens (Wikipedia), Markdown-wrapped balanced parens,
    //    adjacent Markdown links, and internal commas stay completely untouched!
    let text = "Read https://en.wikipedia.org/wiki/Rust_(programming_language) and [Wiki](https://en.wikipedia.org/wiki/Rust_(programming_language)) and [a](https://example.com/a/README.md),[b](https://example.com/b/sku.go) and https://example.com/a,b/c, plus /cmd and README.md";
    let suppressed = suppress_telegram_auto_entities(text);
    assert!(
        suppressed.contains("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
        "Wikipedia balanced-paren URL must stay intact: {suppressed}"
    );
    assert!(
        suppressed.contains("[Wiki](https://en.wikipedia.org/wiki/Rust_(programming_language))"),
        "Markdown-wrapped Wikipedia URL must stay intact: {suppressed}"
    );
    assert!(
        suppressed
            .contains("[a](https://example.com/a/README.md),[b](https://example.com/b/sku.go)"),
        "adjacent comma-separated Markdown links must stay intact: {suppressed}"
    );
    assert!(
        suppressed.contains("https://example.com/a,b/c,"),
        "URL with internal comma must stay intact: {suppressed}"
    );
    assert!(suppressed.contains("/\u{200C}cmd"));
    assert!(suppressed.contains("README.\u{200C}md"));

    // 3. P2 SMTP fractional pixel width (`0.5px` -> `1`, `120.4px` -> `120`, `0.0px` -> `0`).
    let frac_html = r#"<img src="https://cdn.example.com/sub.png" width="0.5px"><img src="https://cdn.example.com/frac.png" width="120.4px"><img src="https://cdn.example.com/zero.png" width="0.0px">"#;
    let rewritten = rewrite_body_html_for_email(frac_html);
    assert!(
        rewritten.contains(r#"src="https://cdn.example.com/sub.png" width="1" "#),
        "0.5px image must clamp to width=1 (never 592):\n{rewritten}"
    );
    assert!(
        rewritten.contains(r#"src="https://cdn.example.com/frac.png" width="120" "#),
        "120.4px image must round to width=120:\n{rewritten}"
    );
    assert!(
        rewritten.contains(r#"src="https://cdn.example.com/zero.png" width="0" "#),
        "0.0px image must stay width=0:\n{rewritten}"
    );
}

// =============================================================================
// v0.3.3 Tests: Bluesky HLS (.m3u8) Remux & Upload, Redesigned CompactCard,
// and `show_read_original: false` Across All 3 Telegram Modes
// =============================================================================

fn build_synthetic_ts_segment_bytes() -> Vec<u8> {
    let sps: &[u8] = &[
        0x67, 0x42, 0xC0, 0x15, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x62, 0xE4, 0x80,
    ];
    let pps: &[u8] = &[0x68, 0xCB, 0x8C, 0xB2];
    let idr: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x33, 0xFF];
    let non_idr: &[u8] = &[0x41, 0x9A, 0x24, 0x6C, 0x41];
    let adts: [u8; 11] = [
        0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x7F, 0xFC, 0x21, 0x10, 0x04, 0x60,
    ];

    let mut f1 = Vec::new();
    for nal in [sps, pps, idr] {
        f1.extend_from_slice(&[0, 0, 0, 1]);
        f1.extend_from_slice(nal);
    }
    let mut f2 = Vec::new();
    f2.extend_from_slice(&[0, 0, 0, 1]);
    f2.extend_from_slice(non_idr);

    let mut pat = [0xFFu8; 188];
    pat[0] = 0x47;
    pat[1] = 0x40;
    pat[2] = 0x00;
    pat[3] = 0x10;
    pat[4] = 0x00;
    let pat_sec = [
        0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE1, 0x00, 0, 0, 0, 0,
    ];
    pat[5..5 + pat_sec.len()].copy_from_slice(&pat_sec);

    let mut pmt = [0xFFu8; 188];
    pmt[0] = 0x47;
    pmt[1] = 0x41;
    pmt[2] = 0x00;
    pmt[3] = 0x10;
    pmt[4] = 0x00;
    let pmt_sec = [
        0x02, 0xB0, 0x17, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x01, 0xF0, 0x00, 0x1B, 0xE1, 0x01,
        0xF0, 0x00, 0x0F, 0xE1, 0x02, 0xF0, 0x00, 0, 0, 0, 0,
    ];
    pmt[5..5 + pmt_sec.len()].copy_from_slice(&pmt_sec);

    let make_pes_pkt = |pid: u16, sid: u8, pts: u64, payload: &[u8]| -> [u8; 188] {
        let mut pes = Vec::new();
        pes.extend_from_slice(&[0x00, 0x00, 0x01, sid]);
        pes.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
        pes.push(0x80);
        pes.push(0x80);
        pes.push(5);
        pes.push(0x21 | (((pts >> 30) as u8 & 0x07) << 1));
        pes.push(((pts >> 22) & 0xFF) as u8);
        pes.push(0x01 | (((pts >> 15) as u8 & 0x7F) << 1));
        pes.push(((pts >> 7) & 0xFF) as u8);
        pes.push(0x01 | ((pts as u8 & 0x7F) << 1));
        pes.extend_from_slice(payload);

        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        let pad = 184usize.saturating_sub(pes.len());
        pkt[3] = 0x30;
        pkt[4] = (pad - 1) as u8;
        if pad >= 2 {
            pkt[5] = 0x00;
        }
        pkt[4 + pad..4 + pad + pes.len()].copy_from_slice(&pes);
        pkt
    };

    let mut out = Vec::new();
    out.extend_from_slice(&pat);
    out.extend_from_slice(&pmt);
    out.extend_from_slice(&make_pes_pkt(0x0101, 0xE0, 90_000, &f1));
    out.extend_from_slice(&make_pes_pkt(0x0101, 0xE0, 93_000, &f2));
    out.extend_from_slice(&make_pes_pkt(0x0102, 0xC0, 90_000, &adts));
    out
}

#[tokio::test]
async fn telegram_hls_m3u8_remux_and_upload_in_media_and_rich_modes() {
    use feedcourier::ingest::html::sanitize_and_extract_html;

    // 1. Verify Bluesky `<video poster="..."><source src="...playlist.m3u8" type="application/x-mpegURL">`
    //    HTML extraction captures poster_url, classifies m3u8 as Video, and strips browser fallback text!
    let media_origin = MockServer::start().await;
    let poster_url = format!("{}/watch/cid/thumbnail.jpg", media_origin.uri());
    let master_url = format!("{}/watch/cid/playlist.m3u8", media_origin.uri());
    let bsky_title = "Ian Eagle's call was incredible. holy shit";
    let bsky_html = format!(
        r#"{bsky_title}<br><video controls="" poster="{poster_url}" preload="metadata"><source src="{master_url}" type="application/x-mpegURL">Your browser does not support HTML5 video playback.</video><br>"#
    );

    let extracted = sanitize_and_extract_html(&bsky_html, None);
    assert!(
        !extracted
            .plain_text
            .contains("Your browser does not support"),
        "HTML5 video fallback text must be stripped: {}",
        extracted.plain_text
    );
    assert_eq!(extracted.inline_media.len(), 1);
    assert_eq!(extracted.inline_media[0].kind, MediaAttachmentKind::Video);
    assert_eq!(extracted.inline_media[0].url, master_url);
    assert_eq!(
        extracted.inline_media[0].poster_url.as_deref(),
        Some(poster_url.as_str())
    );

    // Mount HLS master playlist -> 720p media playlist -> synthetic .ts segment + JPEG poster.
    let master_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-STREAM-INF:BANDWIDTH=1031085,CODECS=\"avc1.4d401e,mp4a.40.2\",RESOLUTION=642x360
360p/video.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3575159,CODECS=\"avc1.4d4020,mp4a.40.2\",RESOLUTION=1284x720
720p/video.m3u8
";
    let media_720p = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:4.000,
video0.ts
#EXT-X-ENDLIST
";
    let ts_bytes = build_synthetic_ts_segment_bytes();
    let jpeg_bytes: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];

    Mock::given(method("GET"))
        .and(path("/watch/cid/playlist.m3u8"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.apple.mpegurl")
                .set_body_string(master_m3u8),
        )
        .mount(&media_origin)
        .await;
    Mock::given(method("GET"))
        .and(path("/watch/cid/720p/video.m3u8"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.apple.mpegurl")
                .set_body_string(media_720p),
        )
        .mount(&media_origin)
        .await;
    Mock::given(method("GET"))
        .and(path("/watch/cid/720p/video0.ts"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "video/mp2t")
                .set_body_bytes(ts_bytes),
        )
        .mount(&media_origin)
        .await;
    Mock::given(method("GET"))
        .and(path("/watch/cid/thumbnail.jpg"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/jpeg")
                .set_body_bytes(jpeg_bytes),
        )
        .mount(&media_origin)
        .await;

    let tg_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOK_HLS/sendVideo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 7001 }
        })))
        .mount(&tg_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botTOK_HLS/sendRichMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 7002 }
        })))
        .mount(&tg_server)
        .await;

    let fetcher = Arc::new(DefaultMediaStreamFetcher::new().with_allow_private_for_tests(true));
    let sender = TelegramSender::with_media_fetcher(fetcher)
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");

    let feed = sample_feed(50, "Bluesky");
    let mut entry = sample_entry("bsky-hls", extracted.inline_media);
    entry.title = Some(bsky_title.to_owned());
    entry.content_html = Some(extracted.content_html);
    entry.summary_text = extracted.summary_text;
    entry.first_sentence = extracted.first_sentence;
    entry.canonical_url = Some("https://bsky.app/profile/arif.bsky.social/post/3n3z".to_owned());
    entry.author = Some("Arif Hasan".to_owned());

    let route = sample_route(50, RouteOptions::default());
    let channel = sample_channel(ChannelKind::Telegram, r#"{"supports_rich_message":true}"#);
    let destination = sample_destination();
    let task = sample_task(50);
    let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_HLS".to_owned(),
        api_base_url: Some(tg_server.uri()),
    });
    let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100999".to_owned(),
        message_thread_id: None,
    });

    // 2. Test MediaMode HLS -> remuxed Faststart MP4 + poster cover via `sendVideo` multipart!
    let media_ctx = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    let media_res = sender.send(&media_ctx).await.expect("media HLS send");
    assert!(matches!(media_res, DeliveryOutcome::Delivered { .. }));

    // 3. Test RichMessage HLS -> `sendRichMessage` multipart with `tg://video?id=hls_vid_0` + `attach://hls_cov_0`!
    let rich_ctx = DeliveryContext {
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::RichMessage,
            ..RouteOptions::default()
        },
        ..media_ctx
    };
    let rich_res = sender.send(&rich_ctx).await.expect("rich HLS send");
    assert!(matches!(rich_res, DeliveryOutcome::Delivered { .. }));

    let reqs = tg_server.received_requests().await.expect("tg reqs");
    assert_eq!(reqs.len(), 2);

    // Inspect sendVideo multipart
    assert_eq!(reqs[0].url.path(), "/botTOK_HLS/sendVideo");
    let sv_body = String::from_utf8_lossy(&reqs[0].body);
    assert!(sv_body.contains("Content-Type: video/mp4"), "{sv_body}");
    assert!(sv_body.contains("ftyp"), "must contain MP4 ftyp box");
    assert!(sv_body.contains("name=\"width\"\r\n\r\n320"), "{sv_body}");
    assert!(sv_body.contains("name=\"height\"\r\n\r\n240"), "{sv_body}");
    assert!(
        sv_body.contains("name=\"cover\"\r\n\r\nattach://cover0"),
        "{sv_body}"
    );
    assert!(sv_body.contains("name=\"cover0\""), "{sv_body}");

    // Inspect sendRichMessage multipart
    assert_eq!(reqs[1].url.path(), "/botTOK_HLS/sendRichMessage");
    let sr_body = String::from_utf8_lossy(&reqs[1].body);
    assert!(sr_body.contains("tg://video?id=hls_vid_0"), "{sr_body}");
    assert!(sr_body.contains("attach://hls_vid_0"), "{sr_body}");
    assert!(sr_body.contains("attach://hls_cov_0"), "{sr_body}");
    assert!(sr_body.contains("name=\"hls_vid_0\""), "{sr_body}");
    assert!(sr_body.contains("name=\"hls_cov_0\""), "{sr_body}");

    // 4. Verify CompactCard on Bluesky post omits duplicate title & stripped video fallback text!
    let bsky_compact = format_compact_card_html(&feed, &entry);
    assert!(
        bsky_compact.starts_with(
            "<b>Ian Eagle's call was incredible. holy shit</b>\n\n<i>Bluesky · Arif Hasan"
        ),
        "Bluesky post where body == title + video must not repeat title or video fallback text:\n{bsky_compact}"
    );
}

#[tokio::test]
async fn telegram_show_read_original_false_and_structured_compact_card() {
    use feedcourier::channels::telegram::{
        build_rich_message_payload_with_display_options,
        format_media_mode_caption_with_display_options,
    };

    let feed = sample_feed(60, "Tech Digest");
    let mut entry = sample_entry("structured-digest", Vec::new());
    entry.title = Some("Release 0.3.3 Highlights".to_owned());
    entry.content_html = Some(
        "<p>Release 0.3.3 Highlights</p><p>First paragraph stays crisp and readable.</p><ul><li>Native HLS remuxing</li><li>Dead-letter RSS inspector</li></ul><video>Your browser does not support HTML5 video.</video>"
            .to_owned(),
    );
    entry.canonical_url = Some("https://blog.example.com/v0-3-3".to_owned());

    // 1. CompactCard renders structured paragraphs + bullet list, strips duplicate leading title
    //    paragraph & video fallback text, and uses ZERO blockquote tags!
    let compact = format_compact_card_html(&feed, &entry);
    assert!(!compact.contains("<blockquote"), "{compact}");
    assert!(
        !compact.contains("Your browser does not support"),
        "{compact}"
    );
    assert_eq!(
        compact.matches("Release 0.3.3 Highlights").count(),
        1,
        "leading title paragraph must be deduplicated:\n{compact}"
    );
    assert!(
        compact.contains("First paragraph stays crisp and readable.\n\n• Native HLS remuxing\n• Dead-letter RSS inspector"),
        "CompactCard must preserve paragraph breaks and bullet lists:\n{compact}"
    );

    // 2. `show_read_original = false` omits link button in RichMessage and trailing Link in MediaMode.
    let overrides = feedcourier::plugins::RenderOverrides::default();
    let rich_hidden = build_rich_message_payload_with_display_options(
        &feed,
        &entry,
        AppLocale::En,
        chrono_tz::UTC,
        &overrides,
        false,
    );
    let rich_json = serde_json::to_string(&rich_hidden).unwrap();
    assert!(
        !rich_json.contains("Read original") && !rich_json.contains("tg-buttons"),
        "RichMessage with show_read_original=false must omit Read original button: {rich_json}"
    );

    let media_cap_hidden = format_media_mode_caption_with_display_options(
        &feed,
        &entry,
        MAX_CAPTION_UTF16_UNITS,
        AppLocale::En,
        &overrides,
        false,
    );
    assert!(
        media_cap_hidden.is_empty(),
        "MediaMode caption with show_read_original=false must be completely empty (pure media): {media_cap_hidden}"
    );

    // 3. Wiremock check: CompactCard sendMessage omits `reply_markup` when `show_read_original = false`.
    let tg_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOK_HIDE/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 8001 }
        })))
        .mount(&tg_server)
        .await;

    let sender = TelegramSender::new()
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");
    let route = sample_route(60, RouteOptions::default());
    let channel = sample_channel(ChannelKind::Telegram, "{}");
    let destination = sample_destination();
    let task = sample_task(60);
    let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_HIDE".to_owned(),
        api_base_url: Some(tg_server.uri()),
    });
    let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100555".to_owned(),
        message_thread_id: None,
    });
    let ctx = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::CompactCard,
            show_read_original: false,
            ..RouteOptions::default()
        },
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides,
        smtp_delivery: None,
    };
    let outcome = sender.send(&ctx).await.expect("compact hidden send");
    assert!(matches!(outcome, DeliveryOutcome::Delivered { .. }));

    let reqs = tg_server.received_requests().await.expect("reqs");
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert!(
        body.get("reply_markup").is_none(),
        "CompactCard with show_read_original=false must omit reply_markup: {body}"
    );
    assert!(
        body["text"]
            .as_str()
            .unwrap()
            .starts_with("<b>Release 0.3.3 Highlights</b>"),
        "title must remain clean plain bold text without hyperlink: {body}"
    );
}

#[tokio::test]
async fn telegram_media_mode_strict_pure_media_behavior() {
    let tg_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOK_PURE/sendPhoto"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 9101 }
        })))
        .mount(&tg_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botTOK_PURE/sendMediaGroup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": [
                { "message_id": 9102 },
                { "message_id": 9103 }
            ]
        })))
        .mount(&tg_server)
        .await;

    let sender = TelegramSender::new()
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");
    let feed = sample_feed(61, "Photo Stream");
    let route = sample_route(61, RouteOptions::default());
    let channel = sample_channel(ChannelKind::Telegram, "{}");
    let destination = sample_destination();
    let task = sample_task(61);
    let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_PURE".to_owned(),
        api_base_url: Some(tg_server.uri()),
    });
    let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100999".to_owned(),
        message_thread_id: None,
    });
    let pure_opts = RouteOptions {
        telegram_mode: TelegramDeliveryMode::MediaMode,
        show_read_original: false,
        ..RouteOptions::default()
    };

    // Case 1: 0-media text-only entry -> silently skipped with ZERO Telegram API requests.
    let mut text_only = sample_entry("pure-text-only", Vec::new());
    text_only.author = Some("Alice".to_owned());
    text_only.first_sentence = Some("Text only post".to_owned());
    text_only.canonical_url = Some("https://example.com/text-only".to_owned());
    let ctx_zero = DeliveryContext {
        task: &task,
        entry: &text_only,
        feed: &feed,
        route: &route,
        route_options: pure_opts.clone(),
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: feedcourier::plugins::RenderOverrides::default(),
        smtp_delivery: None,
    };
    let out_zero = sender.send(&ctx_zero).await.expect("zero-media pure send");
    match out_zero {
        DeliveryOutcome::Delivered {
            status_code,
            diagnostic,
            ..
        } => {
            assert_eq!(status_code, None);
            assert!(
                diagnostic
                    .as_deref()
                    .unwrap_or("")
                    .contains("Skipped pure-media delivery"),
                "expected pure-media skip diagnostic, got: {diagnostic:?}"
            );
        }
        other => panic!("expected Delivered skip for 0-media pure mode, got {other:?}"),
    }
    assert!(
        tg_server
            .received_requests()
            .await
            .expect("reqs")
            .is_empty(),
        "0-media pure-media entry must make ZERO Telegram API requests"
    );

    // Case 2: Multi-photo entry -> sends media group with ZERO caption/parse_mode.
    let mut album_entry = sample_entry(
        "pure-album",
        vec![
            MediaAttachment {
                kind: MediaAttachmentKind::Image,
                url: "https://cdn.example.com/p1.jpg".to_owned(),
                mime_type: Some("image/jpeg".to_owned()),
                length_bytes: Some(1024),
                caption: None,
                poster_url: None,
            },
            MediaAttachment {
                kind: MediaAttachmentKind::Image,
                url: "https://cdn.example.com/p2.jpg".to_owned(),
                mime_type: Some("image/jpeg".to_owned()),
                length_bytes: Some(1024),
                caption: None,
                poster_url: None,
            },
        ],
    );
    album_entry.author = Some("Author Should Hide".to_owned());
    album_entry.first_sentence = Some("First sentence should hide".to_owned());
    album_entry.canonical_url = Some("https://example.com/album".to_owned());
    let ctx_album = DeliveryContext {
        task: &task,
        entry: &album_entry,
        feed: &feed,
        route: &route,
        route_options: pure_opts.clone(),
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: feedcourier::plugins::RenderOverrides::default(),
        smtp_delivery: None,
    };
    let out_album = sender.send(&ctx_album).await.expect("pure album send");
    assert!(matches!(out_album, DeliveryOutcome::Delivered { .. }));
    let reqs = tg_server.received_requests().await.expect("reqs");
    assert_eq!(reqs.len(), 1);
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    let media_arr = body["media"].as_array().expect("media array");
    assert_eq!(media_arr.len(), 2);
    for item in media_arr {
        assert!(
            item.get("caption").is_none() && item.get("parse_mode").is_none(),
            "pure-media album items must omit caption & parse_mode: {body}"
        );
    }

    // Case 3: Partial invalid media + valid photo -> sends only valid photo without caption or
    // degraded link text, while recording `[warn]` diagnostic.
    let partial_entry = sample_entry(
        "pure-partial",
        vec![
            MediaAttachment {
                kind: MediaAttachmentKind::Image,
                url: "ftp://invalid.example.com/bad.jpg".to_owned(),
                mime_type: Some("image/jpeg".to_owned()),
                length_bytes: Some(1024),
                caption: None,
                poster_url: None,
            },
            MediaAttachment {
                kind: MediaAttachmentKind::Image,
                url: "https://cdn.example.com/ok.jpg".to_owned(),
                mime_type: Some("image/jpeg".to_owned()),
                length_bytes: Some(1024),
                caption: None,
                poster_url: None,
            },
        ],
    );
    let ctx_partial = DeliveryContext {
        task: &task,
        entry: &partial_entry,
        feed: &feed,
        route: &route,
        route_options: pure_opts.clone(),
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: feedcourier::plugins::RenderOverrides::default(),
        smtp_delivery: None,
    };
    let out_partial = sender.send(&ctx_partial).await.expect("pure partial send");
    match out_partial {
        DeliveryOutcome::Delivered { diagnostic, .. } => {
            assert!(
                diagnostic.as_deref().unwrap_or("").contains("[warn] "),
                "partial failure must still record [warn] diagnostic: {diagnostic:?}"
            );
        }
        other => panic!("expected Delivered for partial pure-media entry, got {other:?}"),
    }
    let reqs = tg_server.received_requests().await.expect("reqs");
    assert_eq!(reqs.len(), 2, "must not send extra degraded text message");
    let photo_body: Value = serde_json::from_slice(&reqs[1].body).unwrap();
    assert!(
        photo_body.get("caption").is_none() && photo_body.get("parse_mode").is_none(),
        "pure-media partial sendPhoto must omit caption & degraded links: {photo_body}"
    );

    // Case 4: All media permanently ineligible -> PermanentFailure (dead_letter), ZERO text fallback!
    let all_bad_entry = sample_entry(
        "pure-all-bad",
        vec![MediaAttachment {
            kind: MediaAttachmentKind::Image,
            url: "ftp://invalid.example.com/only-bad.jpg".to_owned(),
            mime_type: Some("image/jpeg".to_owned()),
            length_bytes: Some(1024),
            caption: None,
            poster_url: None,
        }],
    );
    let ctx_bad = DeliveryContext {
        task: &task,
        entry: &all_bad_entry,
        feed: &feed,
        route: &route,
        route_options: pure_opts,
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: feedcourier::plugins::RenderOverrides::default(),
        smtp_delivery: None,
    };
    let out_bad = sender.send(&ctx_bad).await.expect("pure all-bad send");
    assert!(
        matches!(out_bad, DeliveryOutcome::PermanentFailure { .. }),
        "all-failed pure-media entry must dead-letter instead of sending degraded text: {out_bad:?}"
    );
    let reqs_after_bad = tg_server.received_requests().await.expect("reqs");
    assert_eq!(
        reqs_after_bad.len(),
        2,
        "all-failed pure-media entry must make ZERO sendMessage fallback requests"
    );
}

#[tokio::test]
async fn media_mode_retries_transient_failures_caches_url_bypass_hosts_and_transcodes_large_images()
{
    use std::io::Cursor;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb, RgbImage};

    fn make_png(w: u32, h: u32) -> Bytes {
        let img: RgbImage = ImageBuffer::from_fn(w, h, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .expect("encode png");
        Bytes::from(out)
    }

    struct FlakyPixivFetcher {
        pngs: HashMap<String, Bytes>,
        p3_attempts: AtomicUsize,
        fail_p3_until: usize,
        permanent_404_urls: Vec<String>,
    }

    #[async_trait]
    impl MediaStreamFetcher for FlakyPixivFetcher {
        async fn fetch_media(
            &self,
            url: &str,
            _max_bytes: usize,
            _use_proxy: bool,
        ) -> AppResult<FetchedMedia> {
            if self.permanent_404_urls.iter().any(|u| u == url) {
                return Err(AppError::Upstream(format!(
                    "media origin '{url}' returned HTTP 404 Not Found"
                )));
            }
            if url.ends_with("_p3.png") {
                let n = self.p3_attempts.fetch_add(1, Ordering::SeqCst);
                if n < self.fail_p3_until {
                    return Err(AppError::Upstream(format!(
                        "media stream idle read timeout after 30s fetching '{url}'"
                    )));
                }
            }
            let bytes = self.pngs.get(url).expect("known png url").clone();
            Ok(FetchedMedia {
                bytes,
                content_type: Some("image/png".to_owned()),
                filename: url.rsplit('/').next().unwrap_or("img.png").to_owned(),
            })
        }
    }

    struct TgMediaGroupRecorder {
        url_calls: Arc<AtomicUsize>,
        multipart_calls: Arc<AtomicUsize>,
        multipart_bodies: Arc<StdMutex<Vec<String>>>,
    }

    impl Respond for TgMediaGroupRecorder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let ct = request
                .headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if ct.contains("application/json") {
                self.url_calls.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(400).set_body_json(json!({
                    "ok": false,
                    "error_code": 400,
                    "description": "Bad Request: failed to get HTTP URL content"
                }))
            } else {
                self.multipart_calls.fetch_add(1, Ordering::SeqCst);
                self.multipart_bodies
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request.body).into_owned());
                ResponseTemplate::new(200).set_body_json(json!({
                    "ok": true,
                    "result": [
                        { "message_id": 9101 },
                        { "message_id": 9102 },
                        { "message_id": 9103 },
                        { "message_id": 9104 },
                        { "message_id": 9105 }
                    ]
                }))
            }
        }
    }

    let tg_server = MockServer::start().await;
    let url_calls = Arc::new(AtomicUsize::new(0));
    let multipart_calls = Arc::new(AtomicUsize::new(0));
    let multipart_bodies = Arc::new(StdMutex::new(Vec::new()));

    Mock::given(method("POST"))
        .and(path("/botTOK_PIXIV/sendMediaGroup"))
        .respond_with(TgMediaGroupRecorder {
            url_calls: Arc::clone(&url_calls),
            multipart_calls: Arc::clone(&multipart_calls),
            multipart_bodies: Arc::clone(&multipart_bodies),
        })
        .mount(&tg_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/botTOK_PIXIV/sendDocument"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 9201 }
        })))
        .mount(&tg_server)
        .await;

    let small_png = make_png(120, 200);
    // p2 is 600x9600 (`w + h = 10200 > 10000`, ratio 16:1 <= 20:1) -> must transcode to JPEG Photo staying in album!
    let huge_dim_png = make_png(600, 9600);
    // p4 is 300x7000 (`ratio = 23.3:1 > 20:1`) -> must promote cleanly to lossless Document!
    let long_strip_png = make_png(300, 7000);

    let mut pngs = HashMap::new();
    let urls: Vec<String> = (0..5)
        .map(|i| format!("https://i.pixiv.re/img-original/121555597_p{i}.png"))
        .collect();
    pngs.insert(urls[0].clone(), small_png.clone());
    pngs.insert(urls[1].clone(), small_png.clone());
    pngs.insert(urls[2].clone(), huge_dim_png);
    pngs.insert(urls[3].clone(), small_png.clone());
    pngs.insert(urls[4].clone(), long_strip_png);

    // Fail p3 on both initial + in-place retry during task attempt 1 (2 calls), then succeed on attempt 2!
    let fetcher = Arc::new(FlakyPixivFetcher {
        pngs,
        p3_attempts: AtomicUsize::new(0),
        fail_p3_until: 2,
        permanent_404_urls: vec![],
    });
    let sender =
        TelegramSender::with_media_fetcher(Arc::clone(&fetcher) as Arc<dyn MediaStreamFetcher>)
            .with_ssrf_allowlist(&["127.0.0.1/32"])
            .expect("allowlist")
            .with_max_delivery_attempts(3)
            .with_media_retry_backoff(Duration::from_millis(5));

    let feed = sample_feed(70, "Pixiv Feed");
    let route = sample_route(70, RouteOptions::default());
    let channel = sample_channel(ChannelKind::Telegram, "{}");
    let destination = sample_destination();
    let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_PIXIV".to_owned(),
        api_base_url: Some(tg_server.uri()),
    });
    let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100777".to_owned(),
        message_thread_id: None,
    });
    let entry = sample_entry(
        "pixiv-5-images",
        urls.iter()
            .map(|u| MediaAttachment {
                url: u.clone(),
                mime_type: Some("image/png".to_owned()),
                kind: MediaAttachmentKind::Image,
                length_bytes: None,
                caption: None,
                poster_url: None,
            })
            .collect(),
    );

    // Attempt 1 (`attempt_count = 1 < 3`):
    // - URL pass fails once -> caches `i.pixiv.re` in 6h bypass cache!
    // - p3 times out twice (initial + 1 in-place retry) -> returns `DeliveryOutcome::Retry`
    //   with ZERO incomplete multipart album uploaded!
    let mut task = sample_task(70);
    task.attempt_count = 1;
    let ctx1 = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let out1 = sender.send(&ctx1).await.expect("attempt 1");
    assert!(
        matches!(out1, DeliveryOutcome::Retry { .. }),
        "transient media timeout before final attempt must return Retry (not partial links), got: {out1:?}"
    );
    assert_eq!(
        url_calls.load(Ordering::SeqCst),
        1,
        "URL pass tried once on cold host"
    );
    assert_eq!(
        multipart_calls.load(Ordering::SeqCst),
        0,
        "must not send partial album when transient retries remain"
    );
    assert_eq!(
        fetcher.p3_attempts.load(Ordering::SeqCst),
        2,
        "p3 must be retried once in-place (1 initial + 1 retry = 2)"
    );

    // Attempt 2 (`attempt_count = 2 < 3`):
    // - `i.pixiv.re` is now in URL bypass cache -> `url_calls` stays 1 (0 wasted URL wait!)
    // - p3 succeeds -> p0,p1,p2(transcoded .jpg!),p3 deliver as a 4-photo `sendMediaGroup`,
    //   and p4 (300x7000 long strip) delivers as a lossless `sendDocument`!
    task.attempt_count = 2;
    let ctx2 = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let out2 = sender.send(&ctx2).await.expect("attempt 2");
    match out2 {
        DeliveryOutcome::Delivered { diagnostic, .. } => {
            let diag = diagnostic.unwrap_or_default();
            assert!(
                !diag.contains("[warn] "),
                "clean 5/5 album delivery should have zero warnings: {diag}"
            );
        }
        other => panic!("expected Delivered on attempt 2, got {other:?}"),
    }
    assert_eq!(
        url_calls.load(Ordering::SeqCst),
        1,
        "cached bypass host i.pixiv.re must skip URL pass completely on subsequent sends"
    );
    assert_eq!(multipart_calls.load(Ordering::SeqCst), 1);
    let mp_body = multipart_bodies.lock().unwrap()[0].clone();
    assert!(
        mp_body.contains("121555597_p2.jpg"),
        "5500x5500 p2 PNG must be transcoded to JPEG photo inside the album"
    );

    // Final attempt (`attempt_count = 3 == max_attempts`) with persistent transient timeout:
    // must gracefully degrade the failing item to a link AND attach `[warn] ` diagnostic!
    let always_timeout_fetcher = Arc::new(FlakyPixivFetcher {
        pngs: HashMap::from([(urls[0].clone(), small_png.clone())]),
        p3_attempts: AtomicUsize::new(0),
        fail_p3_until: 99,
        permanent_404_urls: vec![],
    });
    let sender_final = TelegramSender::with_media_fetcher(always_timeout_fetcher)
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist")
        .with_max_delivery_attempts(3)
        .with_media_retry_backoff(Duration::from_millis(5));

    Mock::given(method("POST"))
        .and(path("/botTOK_PIXIV/sendPhoto"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 9301 }
        })))
        .mount(&tg_server)
        .await;

    let entry_partial = sample_entry(
        "pixiv-final-attempt",
        vec![
            MediaAttachment {
                url: urls[0].clone(),
                mime_type: Some("image/png".to_owned()),
                kind: MediaAttachmentKind::Image,
                length_bytes: None,
                caption: None,
                poster_url: None,
            },
            MediaAttachment {
                url: urls[3].clone(),
                mime_type: Some("image/png".to_owned()),
                kind: MediaAttachmentKind::Image,
                length_bytes: None,
                caption: None,
                poster_url: None,
            },
        ],
    );
    task.attempt_count = 3;
    let ctx_final = DeliveryContext {
        task: &task,
        entry: &entry_partial,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let out_final = sender_final.send(&ctx_final).await.expect("final attempt");
    match out_final {
        DeliveryOutcome::Delivered { diagnostic, .. } => {
            let diag = diagnostic.unwrap_or_default();
            assert!(
                diag.contains("[warn] ") && diag.contains("Degraded 1 media item(s) to links"),
                "final-attempt degradation must record [warn] diagnostic for Delivered (Warn): {diag}"
            );
        }
        other => {
            panic!("expected best-effort Delivered with [warn] on final attempt, got {other:?}")
        }
    }

    // Permanent 404 on attempt 1 (`attempt_count = 1 < max_attempts`): must NOT burn retry budget;
    // must immediately deliver succeeded image + degraded link with `[warn] `!
    let perm_404_fetcher = Arc::new(FlakyPixivFetcher {
        pngs: HashMap::from([(urls[0].clone(), small_png)]),
        p3_attempts: AtomicUsize::new(0),
        fail_p3_until: 0,
        permanent_404_urls: vec![urls[3].clone()],
    });
    let sender_perm = TelegramSender::with_media_fetcher(perm_404_fetcher)
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist")
        .with_max_delivery_attempts(3)
        .with_media_retry_backoff(Duration::from_millis(5));
    task.attempt_count = 1;
    let ctx_perm = DeliveryContext {
        task: &task,
        entry: &entry_partial,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    let out_perm = sender_perm
        .send(&ctx_perm)
        .await
        .expect("perm 404 attempt 1");
    match out_perm {
        DeliveryOutcome::Delivered { diagnostic, .. } => {
            let diag = diagnostic.unwrap_or_default();
            assert!(
                diag.contains("[warn] ") && diag.contains("Degraded 1 media item(s) to links"),
                "permanent 404 must degrade immediately on attempt 1 with [warn]: {diag}"
            );
        }
        other => {
            panic!("expected immediate Delivered with [warn] for permanent 404, got {other:?}")
        }
    }
}

#[tokio::test]
async fn media_mode_reply_to_root_across_batches_mixed_buckets_and_checkpoint_resume() {
    use feedcourier::channels::telegram::MediaStreamFetcher;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, Ordering};

    // 1. 25-photo entry (3 batches: 10 + 10 + 5) via direct URL mode:
    //    Batch 0 carries caption and NO reply_parameters;
    //    Batch 1 & Batch 2 carry NO caption and reply_parameters pointing to Batch 0's first ID.
    let tg_server = MockServer::start().await;
    let next_id = Arc::new(AtomicI64::new(5001));
    let recorded_json: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let id_counter = Arc::clone(&next_id);
    let rec_json = Arc::clone(&recorded_json);
    Mock::given(method("POST"))
        .and(path("/botTOK_REPLY/sendMediaGroup"))
        .respond_with(move |req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let count = body["media"].as_array().map_or(1, Vec::len);
            rec_json.lock().unwrap().push(body);
            let mut results = Vec::with_capacity(count);
            for _ in 0..count {
                let id = id_counter.fetch_add(1, Ordering::SeqCst);
                results.push(json!({ "message_id": id }));
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": results
            }))
        })
        .mount(&tg_server)
        .await;

    let sender = TelegramSender::new()
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");
    let feed = sample_feed(80, "Pixiv Gallery");
    let media_25: Vec<MediaAttachment> = (0..25)
        .map(|i| MediaAttachment {
            url: format!("https://cdn.example.com/gallery/img_{i}.jpg"),
            mime_type: Some("image/jpeg".to_owned()),
            kind: MediaAttachmentKind::Image,
            length_bytes: Some(250_000),
            caption: None,
            poster_url: None,
        })
        .collect();
    let entry_25 = sample_entry("reply-root-25", media_25);
    let channel = sample_channel(
        ChannelKind::Telegram,
        r#"{"supports_rich_message":true,"supports_local_large_files":false}"#,
    );
    let destination = sample_destination();
    let route = sample_route(
        80,
        RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
    );
    let task = sample_task(route.id);
    let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_REPLY".to_owned(),
        api_base_url: Some(tg_server.uri()),
    });
    let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100888".to_owned(),
        message_thread_id: Some(42),
    });

    let ctx = DeliveryContext {
        task: &task,
        entry: &entry_25,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let out = sender.send(&ctx).await.expect("25-photo delivery");
    assert!(matches!(out, DeliveryOutcome::Delivered { .. }));

    let calls = recorded_json.lock().unwrap().clone();
    assert_eq!(calls.len(), 3, "25 images must split into 3 batches");
    assert!(
        calls[0].get("reply_parameters").is_none(),
        "first batch must NOT carry reply_parameters"
    );
    assert!(
        calls[0]["media"][0]["caption"].is_string(),
        "first batch must carry caption"
    );
    for (idx, call) in calls.iter().enumerate().skip(1) {
        assert_eq!(
            call["reply_parameters"],
            json!({ "message_id": 5001, "allow_sending_without_reply": true }),
            "follow-up batch {idx} must reply to root message 5001"
        );
        assert!(
            call["media"][0].get("caption").is_none(),
            "follow-up batch {idx} must stay cleanly captionless"
        );
    }

    // 2. Checkpoint resumption (`next_batch_offset = 1`, `sent_message_ids = [7777, 7778]`):
    //    Resumed follow-up batches must reply to the persisted root ID `7777`.
    recorded_json.lock().unwrap().clear();
    let media_14: Vec<MediaAttachment> = (0..14)
        .map(|i| MediaAttachment {
            url: format!("https://cdn.example.com/resume/img_{i}.jpg"),
            mime_type: Some("image/jpeg".to_owned()),
            kind: MediaAttachmentKind::Image,
            length_bytes: Some(200_000),
            caption: None,
            poster_url: None,
        })
        .collect();
    let entry_14 = sample_entry("reply-root-resume", media_14);
    let ctx_resume = DeliveryContext {
        task: &task,
        entry: &entry_14,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &channel,
        channel_config: &cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: Some(DeliveryCheckpoint::Telegram {
            next_batch_offset: 1,
            sent_message_ids: vec![7777, 7778],
            degraded_to_compact: false,
        }),
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    let out_resume = sender.send(&ctx_resume).await.expect("resumed delivery");
    assert!(matches!(out_resume, DeliveryOutcome::Delivered { .. }));
    let resumed_calls = recorded_json.lock().unwrap().clone();
    assert_eq!(resumed_calls.len(), 1);
    assert_eq!(
        resumed_calls[0]["reply_parameters"],
        json!({ "message_id": 7777, "allow_sending_without_reply": true }),
        "resumed batch must reply to checkpointed root message 7777"
    );

    // 3. Mixed-bucket single batch (`2 Photos + 1 >20:1 Long-Strip Document + 2 Photos`):
    //    Must split into 3 multipart calls where call #1 is root (6001) and calls #2 & #3 reply to 6001.
    let mut small_png_buf = Vec::new();
    image::RgbImage::from_pixel(64, 64, image::Rgb([40, 120, 200]))
        .write_to(
            &mut std::io::Cursor::new(&mut small_png_buf),
            image::ImageFormat::Png,
        )
        .expect("encode 64x64 png");
    let small_png = Bytes::from(small_png_buf);

    let mut strip_png_buf = Vec::new();
    image::RgbImage::from_pixel(100, 2500, image::Rgb([220, 80, 60]))
        .write_to(
            &mut std::io::Cursor::new(&mut strip_png_buf),
            image::ImageFormat::Png,
        )
        .expect("encode 25:1 long-strip png");
    let strip_png = Bytes::from(strip_png_buf);

    struct StaticMapFetcher(HashMap<String, Bytes>);
    #[async_trait]
    impl MediaStreamFetcher for StaticMapFetcher {
        async fn fetch_media(
            &self,
            url: &str,
            _max_bytes: usize,
            _use_proxy: bool,
        ) -> feedcourier::error::AppResult<FetchedMedia> {
            let bytes = self.0.get(url).cloned().expect("mapped test media");
            Ok(FetchedMedia {
                bytes,
                content_type: Some("image/png".to_owned()),
                filename: url.rsplit('/').next().unwrap_or("img.png").to_owned(),
            })
        }
    }

    let mix_server = MockServer::start().await;
    let mix_calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let mix_id = Arc::new(AtomicI64::new(6001));

    let mc1 = Arc::clone(&mix_calls);
    let id1 = Arc::clone(&mix_id);
    Mock::given(method("POST"))
        .and(path("/botTOK_MIX/sendMediaGroup"))
        .respond_with(move |req: &Request| {
            let ct = req
                .headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if ct.contains("application/json") {
                return ResponseTemplate::new(400).set_body_json(json!({
                    "ok": false,
                    "error_code": 400,
                    "description": "Bad Request: failed to get HTTP URL content"
                }));
            }
            mc1.lock().unwrap().push((
                "sendMediaGroup".to_owned(),
                String::from_utf8_lossy(&req.body).into_owned(),
            ));
            let a = id1.fetch_add(1, Ordering::SeqCst);
            let b = id1.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": [{ "message_id": a }, { "message_id": b }]
            }))
        })
        .mount(&mix_server)
        .await;

    let mc2 = Arc::clone(&mix_calls);
    let id2 = Arc::clone(&mix_id);
    Mock::given(method("POST"))
        .and(path("/botTOK_MIX/sendDocument"))
        .respond_with(move |req: &Request| {
            mc2.lock().unwrap().push((
                "sendDocument".to_owned(),
                String::from_utf8_lossy(&req.body).into_owned(),
            ));
            let id = id2.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "message_id": id }
            }))
        })
        .mount(&mix_server)
        .await;

    let urls = [
        "https://cdn.example.com/mix/p0.png",
        "https://cdn.example.com/mix/p1.png",
        "https://cdn.example.com/mix/long_strip.png",
        "https://cdn.example.com/mix/p3.png",
        "https://cdn.example.com/mix/p4.png",
    ];
    let fetcher = Arc::new(StaticMapFetcher(HashMap::from([
        (urls[0].to_owned(), small_png.clone()),
        (urls[1].to_owned(), small_png.clone()),
        (urls[2].to_owned(), strip_png),
        (urls[3].to_owned(), small_png.clone()),
        (urls[4].to_owned(), small_png),
    ])));
    let mix_sender = TelegramSender::with_media_fetcher(fetcher)
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");
    let mix_entry = sample_entry(
        "reply-root-mixed",
        urls.iter()
            .map(|u| MediaAttachment {
                url: (*u).to_owned(),
                mime_type: Some("image/png".to_owned()),
                kind: MediaAttachmentKind::Image,
                length_bytes: None,
                caption: None,
                poster_url: None,
            })
            .collect(),
    );
    let mix_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_MIX".to_owned(),
        api_base_url: Some(mix_server.uri()),
    });
    let mix_ctx = DeliveryContext {
        task: &task,
        entry: &mix_entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &channel,
        channel_config: &mix_cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let mix_out = mix_sender.send(&mix_ctx).await.expect("mixed bucket send");
    assert!(matches!(mix_out, DeliveryOutcome::Delivered { .. }));

    let recorded_mix = mix_calls.lock().unwrap().clone();
    assert_eq!(
        recorded_mix.len(),
        3,
        "expected PhotoGroup -> Document -> PhotoGroup"
    );
    assert_eq!(recorded_mix[0].0, "sendMediaGroup");
    assert!(
        !recorded_mix[0].1.contains("name=\"reply_parameters\""),
        "first sub-group must NOT include reply_parameters"
    );
    assert_eq!(recorded_mix[1].0, "sendDocument");
    assert!(
        recorded_mix[1].1.contains("name=\"reply_parameters\"")
            && recorded_mix[1].1.contains("\"message_id\":6001")
            && recorded_mix[1]
                .1
                .contains("\"allow_sending_without_reply\":true"),
        "promoted long-strip Document must reply to root message 6001:\n{}",
        recorded_mix[1].1
    );
    assert_eq!(recorded_mix[2].0, "sendMediaGroup");
    assert!(
        recorded_mix[2].1.contains("name=\"reply_parameters\"")
            && recorded_mix[2].1.contains("\"message_id\":6001"),
        "trailing Photo group must also reply to root message 6001:\n{}",
        recorded_mix[2].1
    );
}

#[tokio::test]
async fn telegram_local_bot_api_auto_detection_lazy_probe_and_spooled_mp4_streaming() {
    use feedcourier::channels::telegram::{DefaultMediaStreamFetcher, MediaStreamFetcher};
    use std::sync::Mutex;

    // 1. Auto-detection during `probe_rich_message_capability`:
    //    - `--local` server accepts `file:/` and returns `400 Bad Request: chat not found` -> `Some(true)`
    //    - standard/reverse-proxy server rejects `file:/` with `400 Photo must be uploaded as an InputFile` -> `Some(false)`
    let local_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/botTOK_LOCAL/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "id": 101, "is_bot": true, "username": "local_2g_bot" }
        })))
        .mount(&local_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botTOK_LOCAL/sendRichMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: chat_id is empty"
        })))
        .mount(&local_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botTOK_LOCAL/setChatPhoto"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: chat not found"
        })))
        .mount(&local_server)
        .await;

    let proxy_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/botTOK_PROXY/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "id": 102, "is_bot": true, "username": "proxy_50m_bot" }
        })))
        .mount(&proxy_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botTOK_PROXY/sendRichMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: chat_id is empty"
        })))
        .mount(&proxy_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botTOK_PROXY/setChatPhoto"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: Photo must be uploaded as an InputFile"
        })))
        .mount(&proxy_server)
        .await;

    let sender = TelegramSender::new()
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");

    let local_caps = sender
        .probe_capabilities(
            &TelegramChannelConfig {
                bot_token: "TOK_LOCAL".to_owned(),
                api_base_url: Some(local_server.uri()),
            },
            false,
        )
        .await
        .expect("probe --local server");
    assert!(local_caps.supports_rich_message);
    assert_eq!(local_caps.supports_local_large_files, Some(true));

    let proxy_caps = sender
        .probe_capabilities(
            &TelegramChannelConfig {
                bot_token: "TOK_PROXY".to_owned(),
                api_base_url: Some(proxy_server.uri()),
            },
            false,
        )
        .await
        .expect("probe reverse proxy server");
    assert!(proxy_caps.supports_rich_message);
    assert_eq!(proxy_caps.supports_local_large_files, Some(false));

    // 2. End-to-end disk-spooled streaming + seek-based trailing-`moov` MP4 metadata extraction
    //    + zero leftover `.part` files + lazy `--local` probe unlocking declared `80 MiB` video
    //    on a legacy v0.3.4 channel (`supports_local_large_files` absent from `capabilities_json`).
    let media_origin = MockServer::start().await;
    let spool_dir =
        std::env::temp_dir().join(format!("fc-tg-spool-e2e-{:016x}", rand::random::<u64>()));

    // Build synthetic MP4 with `ftyp` + `64 KiB` `mdat` + trailing `moov` (1280x720, 42s)
    // so a `16 KiB` in-memory threshold forces disk spooling AND seek-based trailing `moov` read!
    let mut mp4 = Vec::new();
    // ftyp (20 bytes)
    mp4.extend_from_slice(&20u32.to_be_bytes());
    mp4.extend_from_slice(b"ftyp");
    mp4.extend_from_slice(b"isom\0\0\x02\0isom");
    // mdat (8 + 65536 bytes)
    let mdat_len = 64 * 1024usize;
    mp4.extend_from_slice(&((8 + mdat_len) as u32).to_be_bytes());
    mp4.extend_from_slice(b"mdat");
    mp4.resize(mp4.len() + mdat_len, 0x33);
    // mvhd v0 (timescale=1000, duration=42000 -> 42s)
    let mut mvhd_payload = vec![0u8; 20];
    mvhd_payload[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd_payload[16..20].copy_from_slice(&42_000u32.to_be_bytes());
    let mut mvhd_box = Vec::new();
    mvhd_box.extend_from_slice(&((8 + mvhd_payload.len()) as u32).to_be_bytes());
    mvhd_box.extend_from_slice(b"mvhd");
    mvhd_box.extend_from_slice(&mvhd_payload);
    // tkhd v0 (identity matrix + 1280x720 fixed 16.16)
    let mut tkhd_payload = vec![0u8; 84];
    tkhd_payload[40..44].copy_from_slice(&(1i32 << 16).to_be_bytes()); // a = 1.0
    tkhd_payload[56..60].copy_from_slice(&(1i32 << 16).to_be_bytes()); // d = 1.0
    tkhd_payload[76..80].copy_from_slice(&(1280u32 << 16).to_be_bytes());
    tkhd_payload[80..84].copy_from_slice(&(720u32 << 16).to_be_bytes());
    let mut tkhd_box = Vec::new();
    tkhd_box.extend_from_slice(&((8 + tkhd_payload.len()) as u32).to_be_bytes());
    tkhd_box.extend_from_slice(b"tkhd");
    tkhd_box.extend_from_slice(&tkhd_payload);
    let mut trak_box = Vec::new();
    trak_box.extend_from_slice(&((8 + tkhd_box.len()) as u32).to_be_bytes());
    trak_box.extend_from_slice(b"trak");
    trak_box.extend_from_slice(&tkhd_box);
    let mut moov_box = Vec::new();
    moov_box.extend_from_slice(&((8 + mvhd_box.len() + trak_box.len()) as u32).to_be_bytes());
    moov_box.extend_from_slice(b"moov");
    moov_box.extend_from_slice(&mvhd_box);
    moov_box.extend_from_slice(&trak_box);
    mp4.extend_from_slice(&moov_box);

    Mock::given(method("GET"))
        .and(path("/big_video.mp4"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "video/mp4")
                .set_body_bytes(mp4),
        )
        .mount(&media_origin)
        .await;

    let uploaded_video_body: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let body_capture = Arc::clone(&uploaded_video_body);
    Mock::given(method("POST"))
        .and(path("/botTOK_LOCAL/sendVideo"))
        .respond_with(move |req: &Request| {
            *body_capture.lock().unwrap() = String::from_utf8_lossy(&req.body).into_owned();
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "message_id": 9100 }
            }))
        })
        .mount(&local_server)
        .await;

    let spooled_fetcher: Arc<dyn MediaStreamFetcher> = Arc::new(
        DefaultMediaStreamFetcher::new()
            .with_allow_private_for_tests(true)
            .with_spool_dir(spool_dir.clone())
            .with_in_memory_threshold(16 * 1024),
    );
    let spooled_sender = TelegramSender::with_media_fetcher(spooled_fetcher)
        .with_ssrf_allowlist(&["127.0.0.1/32"])
        .expect("allowlist");

    let feed = sample_feed(81, "Large Video Feed");
    // Declared 80 MiB triggers the lazy `--local` probe on a legacy v0.3.4 channel lacking
    // `supports_local_large_files`!
    let video_entry = sample_entry(
        "local-80m-video",
        vec![MediaAttachment {
            url: format!("{}/big_video.mp4", media_origin.uri()),
            mime_type: Some("video/mp4".to_owned()),
            kind: MediaAttachmentKind::Video,
            length_bytes: Some(80 * 1024 * 1024),
            caption: None,
            poster_url: None,
        }],
    );
    let legacy_channel = sample_channel(ChannelKind::Telegram, r#"{"supports_rich_message":true}"#);
    let destination = sample_destination();
    let route = sample_route(
        81,
        RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
    );
    let task = sample_task(route.id);
    let local_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_LOCAL".to_owned(),
        api_base_url: Some(local_server.uri()),
    });
    let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100999".to_owned(),
        message_thread_id: None,
    });
    let ctx_local = DeliveryContext {
        task: &task,
        entry: &video_entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &legacy_channel,
        channel_config: &local_cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };

    let out = spooled_sender
        .send(&ctx_local)
        .await
        .expect("lazy --local 80 MiB spooled video delivery");
    match out {
        DeliveryOutcome::Delivered {
            updated_capabilities,
            diagnostic,
            ..
        } => {
            let caps = updated_capabilities.expect("lazy probe must persist updated capabilities");
            assert_eq!(caps["supports_local_large_files"], json!(true));
            assert!(
                !diagnostic.unwrap_or_default().contains("[warn] "),
                "80 MiB declared video on --local must NOT degrade"
            );
        }
        other => panic!("expected Delivered on --local, got {other:?}"),
    }

    let video_mp = uploaded_video_body.lock().unwrap().clone();
    assert!(
        video_mp.contains("name=\"width\"\r\n\r\n1280")
            && video_mp.contains("name=\"height\"\r\n\r\n720")
            && video_mp.contains("name=\"duration\"\r\n\r\n42")
            && video_mp.contains("name=\"supports_streaming\"\r\n\r\ntrue"),
        "spooled MP4 upload must extract trailing-moov dimensions/duration via seek:\n{video_mp}"
    );

    // Zero leftover `.part` files after upload finishes!
    let leftovers: Vec<_> = std::fs::read_dir(&spool_dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(
        leftovers.is_empty(),
        "spooled temp files must be deleted after upload: {leftovers:?}"
    );
    let _ = std::fs::remove_dir_all(&spool_dir);

    // 3. Same 80 MiB declared video against the `50 MiB` reverse proxy (`setChatPhoto` rejects
    //    `file:/`): lazy probe caches `supports_local_large_files = false` and degrades cleanly.
    Mock::given(method("POST"))
        .and(path("/botTOK_PROXY/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 9200 }
        })))
        .mount(&proxy_server)
        .await;

    let proxy_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_PROXY".to_owned(),
        api_base_url: Some(proxy_server.uri()),
    });
    let ctx_proxy = DeliveryContext {
        task: &task,
        entry: &video_entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions {
            telegram_mode: TelegramDeliveryMode::MediaMode,
            ..RouteOptions::default()
        },
        channel: &legacy_channel,
        channel_config: &proxy_cfg,
        destination: &destination,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    let out_proxy = spooled_sender
        .send(&ctx_proxy)
        .await
        .expect("lazy proxy 80 MiB degrade");
    match out_proxy {
        DeliveryOutcome::Delivered {
            updated_capabilities,
            diagnostic,
            ..
        } => {
            let caps = updated_capabilities.expect("lazy probe must persist false on 50 MiB proxy");
            assert_eq!(caps["supports_local_large_files"], json!(false));
            let diag = diagnostic.unwrap_or_default();
            assert!(
                diag.contains("[warn] ") && diag.contains("exceeds 50 MiB"),
                "80 MiB video on 50 MiB reverse proxy must degrade cleanly with [warn]: {diag}"
            );
        }
        other => panic!("expected Delivered (Warn) on 50 MiB proxy, got {other:?}"),
    }
}
