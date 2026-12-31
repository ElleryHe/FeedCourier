//! Integration tests for Wave 1 Rust, Crypto, and SQLite WAL foundation.

use base64::Engine as _;
use tempfile::TempDir;
use tokio_test as _;
use wiremock as _;

use feedcourier::channels::{
    ChannelConfig, ChannelKind, CheckpointSink, DeliveryCheckpoint, DestinationConfig,
    LegacyChannelConfig, NotionChannelConfig, NotionColumnMapping, NotionDestinationConfig,
    RouteOptions, SmtpChannelConfig, SmtpDestinationConfig, SmtpSecurity, TelegramChannelConfig,
    TelegramDeliveryMode, TelegramDestinationConfig,
};
use feedcourier::config::AppConfig;
use feedcourier::crypto::{
    MasterKey, NONCE_LEN, TAG_LEN, generate_mcp_token, generate_session_token, hash_password,
    hash_password_async, hash_token, sha256_hex, verify_password, verify_password_async,
};
use feedcourier::db::Database;
use feedcourier::db::models::{
    CHANNEL_MODEL_VERSION_V2, DeliveryTaskStatus, EntryInsertOutcome, FeedHealthStatus,
    McpTokenScope, MediaAttachment, MediaAttachmentKind, NewChannel, NewDestination, NewEntry,
    NewFeed, NewRoute, SETTING_CHANNEL_MODEL_VERSION, SETTING_SSRF_ALLOWLIST,
};

fn sample_fingerprint(tag: &str) -> String {
    sha256_hex(tag.as_bytes())
}

#[test]
fn master_key_bootstrap_sets_0600_and_reloads_identically() {
    let tmp = TempDir::new().expect("tempdir");
    let nested_dir = tmp.path().join("nested").join("data");
    let config = AppConfig::with_data_dir(&nested_dir);
    let key_path = config.master_key_path();

    assert!(!key_path.exists());

    let key1 = MasterKey::from_config(&config).expect("auto-generate master.key");
    assert!(key_path.exists(), "master.key should be written to disk");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path)
            .expect("stat master.key")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "master.key must have strict 0600 permissions");
    }

    let ciphertext = key1.encrypt(b"secret-channel-payload").expect("encrypt");

    // Second load from disk must read the same key without overwriting it.
    let key2 = MasterKey::from_config(&config).expect("reload master.key");
    assert_eq!(key1.to_hex(), key2.to_hex());
    let decrypted = key2
        .decrypt(&ciphertext)
        .expect("decrypt with reloaded key");
    assert_eq!(decrypted, b"secret-channel-payload");

    // Explicit env/string override (both hex and base64) must work without touching disk.
    let raw_bytes = [0x42u8; 32];
    let hex_key = hex::encode(raw_bytes);
    let b64_key = base64::engine::general_purpose::STANDARD.encode(raw_bytes);
    let unused_path = tmp.path().join("should_not_exist.key");

    let from_hex = MasterKey::load_or_init(Some(&hex_key), &unused_path).expect("hex key");
    let from_b64 = MasterKey::load_or_init(Some(&b64_key), &unused_path).expect("b64 key");
    assert!(!unused_path.exists());
    assert_eq!(from_hex.to_hex(), from_b64.to_hex());

    // Invalid key lengths/formats must fail cleanly.
    assert!(MasterKey::from_encoded("deadbeef").is_err());
    assert!(MasterKey::from_encoded("").is_err());
}

#[test]
fn chacha20poly1305_roundtrip_channel_configs_and_tamper_rejection() {
    let key = MasterKey::generate();
    let other_key = MasterKey::generate();

    // Encrypting identical plaintext twice must yield distinct ciphertexts due to random 12B nonce.
    let c1 = key.encrypt(b"same-plaintext").expect("encrypt 1");
    let c2 = key.encrypt(b"same-plaintext").expect("encrypt 2");
    assert_ne!(c1, c2);
    assert_eq!(c1.len(), NONCE_LEN + b"same-plaintext".len() + TAG_LEN);

    // Tamper with nonce, body, and tag -> all must fail AEAD verification.
    for idx in [0, NONCE_LEN, c1.len() - 1] {
        let mut tampered = c1.clone();
        tampered[idx] ^= 0x01;
        assert!(
            key.decrypt(&tampered).is_err(),
            "flipping bit at byte {idx} must be rejected"
        );
    }

    // Wrong key and truncated payloads must fail.
    assert!(other_key.decrypt(&c1).is_err());
    assert!(key.decrypt(&c1[..NONCE_LEN + TAG_LEN - 1]).is_err());

    // JSON roundtrip for Notion account + destination configs, secret redaction, and shared credential group key.
    let notion_cfg = ChannelConfig::Notion(NotionChannelConfig {
        integration_secret: "ntn_super_secret_integration_token_1234".to_string(),
    });
    let notion_dest = DestinationConfig::Notion(NotionDestinationConfig {
        data_source_id: "ds-2026-03-11-abc".to_string(),
        database_id: Some("db-xyz".to_string()),
        parent_page_id: None,
        column_mapping: NotionColumnMapping::standard(),
    });
    notion_cfg.validate().expect("valid notion config");
    notion_dest.validate().expect("valid notion destination");

    let encrypted = key.encrypt_json(&notion_cfg).expect("encrypt_json");
    let roundtripped: ChannelConfig = key.decrypt_json(&encrypted).expect("decrypt_json");
    assert_eq!(roundtripped.kind(), ChannelKind::Notion);
    assert_eq!(
        notion_cfg.credential_group_key(),
        roundtripped.credential_group_key()
    );

    let redacted = roundtripped.redacted_view();
    let redacted_str = serde_json::to_string(&redacted).expect("serialize redacted");
    assert!(
        !redacted_str.contains("super_secret_integration"),
        "redacted_view must never leak raw secret"
    );

    let encrypted_dest = key.encrypt_json(&notion_dest).expect("encrypt dest");
    let roundtripped_dest: DestinationConfig =
        key.decrypt_json(&encrypted_dest).expect("decrypt dest");
    assert_eq!(roundtripped_dest.kind(), ChannelKind::Notion);
    assert_eq!(roundtripped_dest.view()["column_mapping"]["fc_id"], "FC-ID");
}

#[test]
fn argon2id_password_and_sha256_token_helpers() {
    assert!(hash_password("").is_err(), "empty password must fail");

    let h1 = hash_password("correct-horse-battery-staple").expect("hash 1");
    let h2 = hash_password("correct-horse-battery-staple").expect("hash 2");
    assert!(h1.starts_with("$argon2id$v=19$"));
    assert_ne!(h1, h2, "random salt must produce distinct PHC strings");

    assert!(verify_password("correct-horse-battery-staple", &h1).expect("verify right"));
    assert!(!verify_password("wrong-password", &h1).expect("verify wrong"));

    let (sess_raw, sess_hash) = generate_session_token();
    assert!(sess_raw.starts_with("fcs_"));
    assert_eq!(sess_hash.len(), 64);
    assert_eq!(hash_token(&sess_raw), sess_hash);

    let (mcp_raw, mcp_hash, mcp_prefix) = generate_mcp_token("admin");
    assert!(mcp_raw.starts_with("fcm_adm_"));
    assert_eq!(mcp_hash, hash_token(&mcp_raw));
    assert_eq!(mcp_prefix, &mcp_raw[..12]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn argon2id_async_helpers_do_not_block_single_worker_runtime() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    assert!(
        hash_password_async("").await.is_err(),
        "empty password must fail fast"
    );

    let phc = hash_password_async("correct-horse-battery-staple")
        .await
        .expect("async hash");
    assert!(phc.starts_with("$argon2id$v=19$"));
    assert!(
        verify_password_async("correct-horse-battery-staple", &phc)
            .await
            .expect("async verify right")
    );
    assert!(
        !verify_password_async("wrong-password", &phc)
            .await
            .expect("async verify wrong")
    );
    assert!(
        verify_password_async("correct-horse-battery-staple", "not-a-valid-phc")
            .await
            .is_err(),
        "malformed PHC hash must fail"
    );

    // Spawn more concurrent verifications than the semaphore concurrency cap (4) on a 1-worker
    // runtime and verify a fast timer task completes without waiting for Argon2id to finish.
    let total_tasks = 6usize;
    let completed = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(total_tasks);
    for _ in 0..total_tasks {
        let hash = phc.clone();
        let completed_clone = Arc::clone(&completed);
        handles.push(tokio::spawn(async move {
            let ok = verify_password_async("correct-horse-battery-staple", &hash)
                .await
                .expect("concurrent verify");
            completed_clone.fetch_add(1, Ordering::Release);
            ok
        }));
    }

    // Yield once so the spawned verification tasks begin polling and enter `spawn_blocking`.
    tokio::task::yield_now().await;

    let timer_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
    });
    timer_handle.await.expect("timer task completed");
    let done_when_timer_finished = completed.load(Ordering::Acquire);
    assert!(
        done_when_timer_finished < total_tasks,
        "timer task should complete before all {total_tasks} Argon2id tasks finish (completed={done_when_timer_finished})"
    );

    for handle in handles {
        assert!(handle.await.expect("join verify task"));
    }
    assert_eq!(completed.load(Ordering::Acquire), total_tasks);
}

#[tokio::test]
async fn sqlite_wal_dual_pool_pragmas_and_readonly_enforcement() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("feedcourier.db");
    let db = Database::connect(&db_path, 4).await.expect("connect db");

    assert_eq!(db.write_pool().options().get_max_connections(), 1);
    assert_eq!(db.read_pool().options().get_max_connections(), 4);

    for (label, pool) in [("write", db.write_pool()), ("read", db.read_pool())] {
        let (journal_mode,): (String,) = sqlx::query_as("PRAGMA journal_mode")
            .fetch_one(pool)
            .await
            .expect("journal_mode");
        let (synchronous,): (i64,) = sqlx::query_as("PRAGMA synchronous")
            .fetch_one(pool)
            .await
            .expect("synchronous");
        let (foreign_keys,): (i64,) = sqlx::query_as("PRAGMA foreign_keys")
            .fetch_one(pool)
            .await
            .expect("foreign_keys");
        let (busy_timeout,): (i64,) = sqlx::query_as("PRAGMA busy_timeout")
            .fetch_one(pool)
            .await
            .expect("busy_timeout");

        assert_eq!(
            journal_mode.to_ascii_lowercase(),
            "wal",
            "{label} pool must run in WAL mode"
        );
        // SQLite PRAGMA synchronous: 1 == NORMAL
        assert_eq!(synchronous, 1, "{label} pool must use synchronous = NORMAL");
        assert_eq!(
            foreign_keys, 1,
            "{label} pool must enforce foreign_keys = ON"
        );
        assert_eq!(
            busy_timeout, 5000,
            "{label} pool must configure busy_timeout = 5000"
        );
    }

    // Accidental write via `read_pool` must be rejected by `PRAGMA query_only = ON`.
    let rogue_write = sqlx::query(
        "INSERT INTO system_settings (key, value_json, updated_at) VALUES ('rogue', '1', 1)",
    )
    .execute(db.read_pool())
    .await;
    assert!(
        rogue_write.is_err(),
        "read_pool must reject mutations under query_only = ON"
    );

    db.close().await;
}

#[tokio::test]
async fn idempotent_entries_routes_atomic_lease_takeover_and_quotas() {
    let tmp = TempDir::new().expect("tempdir");
    let key = MasterKey::generate();
    let db = Database::connect(&tmp.path().join("feedcourier.db"), 4)
        .await
        .expect("connect db");

    // 1. Create two feeds.
    let mut nf1 = NewFeed::new("https://blog.rust-lang.org/feed.xml");
    nf1.title = "Rust Blog".to_string();
    nf1.tags = vec!["rust".to_string(), "programming".to_string()];
    let feed1 = db.create_feed(&nf1).await.expect("create feed1");
    assert_eq!(feed1.tags(), vec!["rust", "programming"]);

    let feed2 = db
        .create_feed(&NewFeed::new("https://tokio.rs/blog/index.xml"))
        .await
        .expect("create feed2");

    // 2. Entry fingerprint deduplication per feed.
    let fp = sample_fingerprint("guid:rust-1.100");
    let new_entry = NewEntry {
        feed_id: feed1.id,
        fingerprint_sha256: fp.clone(),
        published_at: Some(1_700_000_000),
        discovered_at: 1_700_000_010,
        title: Some("Announcing Rust 1.100".to_string()),
        canonical_url: Some("https://blog.rust-lang.org/2026/11/rust-1.100/".to_string()),
        author: Some("Rust Release Team".to_string()),
        content_html: Some("<p>Rust 1.100 is here.</p>".to_string()),
        first_sentence: Some("Rust 1.100 is here".to_string()),
        summary_text: Some("Rust 1.100 release highlights.".to_string()),
        media: vec![MediaAttachment {
            url: "https://blog.rust-lang.org/banner.png".to_string(),
            mime_type: Some("image/png".to_string()),
            kind: MediaAttachmentKind::Image,
            length_bytes: Some(4096),
            caption: None,
            poster_url: None,
        }],
    };

    let entry1 = match db.insert_entry_if_new(&new_entry).await.expect("insert 1") {
        EntryInsertOutcome::Inserted(e) => *e,
        EntryInsertOutcome::Duplicate { .. } => panic!("expected fresh insert"),
    };
    // Re-inserting same fingerprint on feed1 -> silent Duplicate hit.
    match db
        .insert_entry_if_new(&new_entry)
        .await
        .expect("insert dup")
    {
        EntryInsertOutcome::Duplicate { existing_id } => assert_eq!(existing_id, entry1.id),
        EntryInsertOutcome::Inserted(_) => panic!("expected duplicate hit"),
    }
    // Same fingerprint on feed2 -> distinct entry allowed.
    let mut entry_on_feed2 = new_entry.clone();
    entry_on_feed2.feed_id = feed2.id;
    assert!(matches!(
        db.insert_entry_if_new(&entry_on_feed2)
            .await
            .expect("insert on feed2"),
        EntryInsertOutcome::Inserted(_)
    ));

    // 3. Create two Telegram channels sharing the SAME bot token (shared credential_group_key),
    //    each with its own destination.
    let tg_cfg_a = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "123456:ABCDEF-shared-bot-token".to_string(),
        api_base_url: None,
    });
    let tg_dest_a = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-1001111111".to_string(),
        message_thread_id: None,
    });
    let tg_cfg_b = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "123456:ABCDEF-shared-bot-token".to_string(),
        api_base_url: None,
    });
    let tg_dest_b = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-1002222222".to_string(),
        message_thread_id: Some(42),
    });
    assert_eq!(
        tg_cfg_a.credential_group_key(),
        tg_cfg_b.credential_group_key()
    );

    let chan_a = db
        .create_channel(&NewChannel {
            name: "TG Main".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: key.encrypt_json(&tg_cfg_a).expect("enc a"),
            credential_group_key: tg_cfg_a.credential_group_key(),
            capabilities_json: r#"{"supports_rich_message":true}"#.to_string(),
            min_interval_secs: 5,
            jitter_max_secs: 3,
            hourly_quota: Some(30),
            daily_quota: Some(200),
            use_proxy: false,
            enabled: true,
        })
        .await
        .expect("create chan_a");
    let dest_a = db
        .create_destination(&NewDestination {
            channel_id: chan_a.id,
            name: "Main Chat".to_string(),
            encrypted_config: key.encrypt_json(&tg_dest_a).expect("enc dest a"),
            enabled: true,
        })
        .await
        .expect("create dest_a");

    let chan_b = db
        .create_channel(&NewChannel {
            name: "TG Topic".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: key.encrypt_json(&tg_cfg_b).expect("enc b"),
            credential_group_key: tg_cfg_b.credential_group_key(),
            capabilities_json: "{}".to_string(),
            min_interval_secs: 5,
            jitter_max_secs: 3,
            hourly_quota: None,
            daily_quota: None,
            use_proxy: false,
            enabled: true,
        })
        .await
        .expect("create chan_b");
    let dest_b = db
        .create_destination(&NewDestination {
            channel_id: chan_b.id,
            name: "Topic Chat".to_string(),
            encrypted_config: key.encrypt_json(&tg_dest_b).expect("enc dest b"),
            enabled: true,
        })
        .await
        .expect("create dest_b");

    let route_a = db
        .create_route(&NewRoute {
            name: "Rust -> TG Main".to_string(),
            feed_ids: vec![feed1.id],
            match_tags: vec![],
            channel_id: chan_a.id,
            destination_id: dest_a.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::MediaMode,
                link_preview: true,
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .expect("create route_a");

    let route_b = db
        .create_route(&NewRoute {
            name: "Rust -> TG Topic".to_string(),
            feed_ids: vec![],
            match_tags: vec!["rust".to_string()],
            channel_id: chan_b.id,
            destination_id: dest_b.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions::default(),
            enabled: true,
        })
        .await
        .expect("create route_b");

    // 4. `(route_id, entry_id)` unique outbox constraint.
    let t0 = 1_700_000_100;
    let task_a = db
        .enqueue_delivery_task(route_a.id, chan_a.id, dest_a.id, entry1.id, t0)
        .await
        .expect("enqueue route_a")
        .expect("must insert first time");
    let dup_a = db
        .enqueue_delivery_task(route_a.id, chan_a.id, dest_a.id, entry1.id, t0)
        .await
        .expect("enqueue duplicate route_a");
    assert!(
        dup_a.is_none(),
        "duplicate (route_id, entry_id) must be ignored idempotently"
    );

    // Enqueueing the same entry for a DIFFERENT route succeeds.
    let task_b = db
        .enqueue_delivery_task(route_b.id, chan_b.id, dest_b.id, entry1.id, t0 + 50)
        .await
        .expect("enqueue route_b")
        .expect("must insert for route_b");

    // 5. Atomic lease claim & mid-flight checkpoint persistence & expired lease takeover!
    let claimed_1 = db
        .claim_next_delivery_task(t0, 60)
        .await
        .expect("claim 1")
        .expect("task_a is due at t0");
    assert_eq!(claimed_1.id, task_a.id);
    assert_eq!(claimed_1.status, DeliveryTaskStatus::Delivering);
    assert_eq!(claimed_1.lease_until, Some(t0 + 60));
    assert_eq!(claimed_1.attempt_count, 1);

    // While lease is active (`t0 + 30 < t0 + 60`) and `task_b` isn't due until `t0 + 50`, nothing can be claimed.
    assert!(
        db.claim_next_delivery_task(t0 + 30, 60)
            .await
            .expect("claim while leased")
            .is_none()
    );

    // Persist a mid-flight checkpoint via CheckpointSink (simulating batch 1 sent before worker SIGKILL).
    let sink = db.checkpoint_sink(task_a.id);
    let cp = DeliveryCheckpoint::Telegram {
        next_batch_offset: 1,
        sent_message_ids: vec![9001, 9002],
        degraded_to_compact: false,
    };
    sink.save_checkpoint(&cp)
        .await
        .expect("persist mid-flight checkpoint");

    // Advance clock to `t0 + 61`: `task_a`'s lease (`t0 + 60`) has expired AND `task_b` (`t0 + 50`) is due.
    // Expired `task_a` must be atomically reclaimed with its checkpoint preserved!
    let reclaimed = db
        .claim_next_delivery_task(t0 + 61, 60)
        .await
        .expect("reclaim expired")
        .expect("must reclaim expired lease");
    assert_eq!(reclaimed.id, task_a.id);
    assert_eq!(reclaimed.status, DeliveryTaskStatus::Delivering);
    assert_eq!(reclaimed.attempt_count, 2);
    assert_eq!(reclaimed.lease_until, Some(t0 + 121));
    assert_eq!(reclaimed.checkpoint().expect("parse cp"), Some(cp.clone()));

    // Complete `task_a` at `t0 + 65`.
    let delivered_a = db
        .mark_task_delivered(task_a.id, t0 + 65, Some(200), Some(&cp), Some("ok"))
        .await
        .expect("deliver task_a");
    assert_eq!(delivered_a.status, DeliveryTaskStatus::Delivered);
    assert!(delivered_a.lease_until.is_none());

    // 6. Shared credential group cooldown blocks `task_b` on `chan_b` until cooldown expires!
    let affected = db
        .set_credential_group_cooldown(&chan_a.credential_group_key, t0 + 200)
        .await
        .expect("cooldown group");
    assert_eq!(affected, 2, "both TG channels share the bot token cooldown");

    assert!(
        db.claim_next_delivery_task(t0 + 100, 60)
            .await
            .expect("blocked by cooldown")
            .is_none(),
        "task_b must not be claimed while shared bot token is in cooldown"
    );

    // Once past `t0 + 200`, `task_b` is claimed; test `deferred` -> `dead_letter` -> `requeue` -> `delivered`.
    let claimed_b = db
        .claim_next_delivery_task(t0 + 201, 60)
        .await
        .expect("claim task_b")
        .expect("cooldown expired");
    assert_eq!(claimed_b.id, task_b.id);
    assert_eq!(claimed_b.attempt_count, 1);

    // Deferring due to quota must restore `attempt_count` back to 0.
    let deferred_b = db
        .mark_task_deferred(task_b.id, t0 + 300, None, None, "hourly quota reached")
        .await
        .expect("defer task_b");
    assert_eq!(deferred_b.status, DeliveryTaskStatus::Deferred);
    assert_eq!(deferred_b.attempt_count, 0);

    let claimed_b2 = db
        .claim_next_delivery_task(t0 + 300, 60)
        .await
        .expect("claim after defer")
        .expect("due at t0 + 300");
    assert_eq!(claimed_b2.attempt_count, 1);

    db.mark_task_dead_letter(task_b.id, t0 + 305, Some(403), None, "bot kicked")
        .await
        .expect("dead letter");
    let requeued = db
        .requeue_all_dead_letter_tasks(t0 + 310)
        .await
        .expect("requeue dead letters");
    assert_eq!(requeued, 1);

    let claimed_b3 = db
        .claim_next_delivery_task(t0 + 310, 60)
        .await
        .expect("claim requeued")
        .expect("requeued task");
    assert_eq!(claimed_b3.id, task_b.id);
    assert_eq!(claimed_b3.attempt_count, 1);

    db.mark_task_delivered(task_b.id, t0 + 315, Some(200), None, Some("sent"))
        .await
        .expect("deliver task_b");

    // 7. Rolling hourly & daily quota usage reflects both individual channel and shared credential group!
    let usage_a = db
        .get_channel_quota_usage(chan_a.id, &chan_a.credential_group_key, t0 + 400)
        .await
        .expect("quota usage");
    assert_eq!(usage_a.channel_last_hour, 1);
    assert_eq!(usage_a.channel_last_day, 1);
    assert_eq!(usage_a.credential_group_last_hour, 2);
    assert_eq!(usage_a.credential_group_last_day, 2);
    assert_eq!(usage_a.last_completed_at, Some(t0 + 315));

    db.close().await;
}

#[tokio::test]
async fn not_exists_payload_gc_covers_delivered_unrouted_deleted_routes_and_protects_retries() {
    let tmp = TempDir::new().expect("tempdir");
    let key = MasterKey::generate();
    let db = Database::connect(&tmp.path().join("feedcourier.db"), 4)
        .await
        .expect("connect db");

    let feed = db
        .create_feed(&NewFeed::new("https://example.com/rss.xml"))
        .await
        .expect("feed");

    let smtp_cfg = ChannelConfig::Smtp(SmtpChannelConfig {
        host: "smtp.example.com".to_string(),
        port: 587,
        username: Some("mailer@example.com".to_string()),
        password: Some("pw".to_string()),
        security: SmtpSecurity::StartTls,
        from_address: "mailer@example.com".to_string(),
        sender_identity: None,
    });
    let smtp_dest = DestinationConfig::Smtp(SmtpDestinationConfig {
        to_addresses: vec!["reader@example.com".to_string()],
        reply_to: None,
    });
    let channel = db
        .create_channel(&NewChannel {
            name: "Email".to_string(),
            kind: ChannelKind::Smtp,
            encrypted_config: key.encrypt_json(&smtp_cfg).expect("enc"),
            credential_group_key: smtp_cfg.credential_group_key(),
            capabilities_json: "{}".to_string(),
            min_interval_secs: 15,
            jitter_max_secs: 5,
            hourly_quota: None,
            daily_quota: None,
            use_proxy: false,
            enabled: true,
        })
        .await
        .expect("channel");
    let dest = db
        .create_destination(&NewDestination {
            channel_id: channel.id,
            name: "Reader Inbox".to_string(),
            encrypted_config: key.encrypt_json(&smtp_dest).expect("enc dest"),
            enabled: true,
        })
        .await
        .expect("dest");

    let keep_route = db
        .create_route(&NewRoute {
            name: "Primary Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: channel.id,
            destination_id: dest.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions::default(),
            enabled: true,
        })
        .await
        .expect("keep_route");

    let ephemeral_route = db
        .create_route(&NewRoute {
            name: "Ephemeral Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: channel.id,
            destination_id: dest.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions::default(),
            enabled: true,
        })
        .await
        .expect("ephemeral_route");

    let retention_secs = 24 * 3600;
    let old_ts = 1_700_000_000;
    let now = old_ts + retention_secs + 600; // 24h10m later

    let make_entry = |slug: &str, discovered_at: i64| NewEntry {
        feed_id: feed.id,
        fingerprint_sha256: sample_fingerprint(slug),
        published_at: Some(discovered_at),
        discovered_at,
        title: Some(format!("Title {slug}")),
        canonical_url: Some(format!("https://example.com/{slug}")),
        author: Some("Author".to_string()),
        content_html: Some(format!("<article>Body for {slug}</article>")),
        first_sentence: Some(format!("Body for {slug}")),
        summary_text: Some(format!("Summary {slug}")),
        media: vec![MediaAttachment {
            url: format!("https://example.com/{slug}.jpg"),
            mime_type: Some("image/jpeg".to_string()),
            kind: MediaAttachmentKind::Image,
            length_bytes: None,
            caption: None,
            poster_url: None,
        }],
    };

    let db_ref = &db;
    let insert = |ne: NewEntry| async move {
        match db_ref.insert_entry_if_new(&ne).await.expect("insert entry") {
            EntryInsertOutcome::Inserted(e) => *e,
            EntryInsertOutcome::Duplicate { .. } => panic!("unexpected dup"),
        }
    };

    // Case 1: Old entry with a `delivered` task -> MUST BE PURGED.
    let e_delivered = insert(make_entry("delivered", old_ts)).await;
    let t_delivered = db
        .enqueue_delivery_task(keep_route.id, channel.id, dest.id, e_delivered.id, old_ts)
        .await
        .unwrap()
        .unwrap();
    db.mark_task_delivered(t_delivered.id, old_ts + 30, Some(250), None, None)
        .await
        .unwrap();

    // Case 2: Old entry that matched ZERO routes (unrouted) -> MUST BE PURGED.
    let e_unrouted = insert(make_entry("unrouted", old_ts)).await;

    // Case 3: Old entry queued on `ephemeral_route`, then `ephemeral_route` is deleted -> MUST BE PURGED.
    let e_deleted_route = insert(make_entry("deleted-route", old_ts)).await;
    db.enqueue_delivery_task(
        ephemeral_route.id,
        channel.id,
        dest.id,
        e_deleted_route.id,
        old_ts + 60,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(db.delete_route(ephemeral_route.id).await.unwrap());

    // Case 4: Old entry with an active `retrying` task -> MUST BE PROTECTED (NOT purged).
    let e_retrying = insert(make_entry("active-retry", old_ts)).await;
    let t_retrying = db
        .enqueue_delivery_task(keep_route.id, channel.id, dest.id, e_retrying.id, old_ts)
        .await
        .unwrap()
        .unwrap();
    db.mark_task_retrying(
        t_retrying.id,
        now + 300,
        Some(421),
        None,
        "421 temp fail, retry later",
    )
    .await
    .unwrap();

    // Case 5: Fresh entry (`now - 600`, inside 24h retention window) -> MUST BE PROTECTED.
    let e_recent = insert(make_entry("recent-unrouted", now - 600)).await;

    // Run GC! Exactly Cases 1, 2, and 3 (3 entries) must be purged.
    let purged_count = db
        .purge_expired_entry_payloads(now, retention_secs)
        .await
        .expect("run GC");
    assert_eq!(purged_count, 3);

    for purged_id in [e_delivered.id, e_unrouted.id, e_deleted_route.id] {
        let row = db.get_entry(purged_id).await.unwrap().unwrap();
        assert_eq!(row.payload_purged_at, Some(now));
        assert!(row.title.is_none());
        assert!(row.canonical_url.is_none());
        assert!(row.content_html.is_none());
        assert!(row.media_json.is_none());
        assert_eq!(
            row.fingerprint_sha256.len(),
            64,
            "fingerprint stays forever"
        );
    }

    // Re-polling a purged entry must STILL hit the permanent fingerprint and never re-enqueue!
    assert!(matches!(
        db.insert_entry_if_new(&make_entry("delivered", now))
            .await
            .unwrap(),
        EntryInsertOutcome::Duplicate { existing_id } if existing_id == e_delivered.id
    ));

    // Active retrying & recent entries still retain full HTML and media payloads.
    for kept_id in [e_retrying.id, e_recent.id] {
        let row = db.get_entry(kept_id).await.unwrap().unwrap();
        assert!(row.payload_purged_at.is_none());
        assert!(row.content_html.is_some());
        assert!(!row.media().is_empty());
    }

    // Once `t_retrying` succeeds, a subsequent GC purges `e_retrying` cleanly!
    db.mark_task_delivered(t_retrying.id, now + 10, Some(250), None, None)
        .await
        .unwrap();
    let purged_after_retry = db
        .purge_expired_entry_payloads(now + 20, retention_secs)
        .await
        .unwrap();
    assert_eq!(purged_after_retry, 1);
    assert!(
        db.get_entry(e_retrying.id)
            .await
            .unwrap()
            .unwrap()
            .is_purged()
    );

    db.close().await;
}

#[tokio::test]
async fn vacuum_into_online_snapshot_backup_and_auth_settings_roundtrip() {
    let tmp = TempDir::new().expect("tempdir");
    let live_path = tmp.path().join("live").join("feedcourier.db");
    let backup_path = tmp.path().join("backups").join("snapshot-01.db");

    let db = Database::connect(&live_path, 2)
        .await
        .expect("connect live");

    // Populate feeds, settings, MCP tokens, and admin sessions.
    let mut nf = NewFeed::new("https://hnrss.org/frontpage");
    nf.title = "Hacker News".to_string();
    let feed = db.create_feed(&nf).await.expect("create feed");
    db.record_feed_poll_failure(
        feed.id,
        3,
        FeedHealthStatus::Backoff,
        Some(1_700_005_000),
        "HTTP 503",
    )
    .await
    .expect("poll failure");

    let allowlist = vec!["10.0.0.0/8".to_string(), "rsshub.internal".to_string()];
    db.set_setting_typed(SETTING_SSRF_ALLOWLIST, &allowlist)
        .await
        .expect("set allowlist");

    let (_raw_mcp, mcp_hash, mcp_prefix) = generate_mcp_token("readonly");
    let created_tok = db
        .create_mcp_token(
            "Claude Desktop",
            &mcp_hash,
            &mcp_prefix,
            McpTokenScope::Readonly,
        )
        .await
        .expect("create mcp token");

    let (_raw_sess, sess_hash) = generate_session_token();
    db.create_session(&sess_hash, 1_900_000_000)
        .await
        .expect("create session");

    db.run_pragma_optimize().await.expect("PRAGMA optimize");

    // Refuse backing up over the live database file itself.
    assert!(db.vacuum_into(&live_path).await.is_err());

    // Execute online hot snapshot while `db` pools remain open and active!
    db.vacuum_into(&backup_path)
        .await
        .expect("VACUUM INTO snapshot");
    assert!(backup_path.exists());

    // Open the snapshot independently and verify data fidelity.
    let snap_db = Database::connect(&backup_path, 1)
        .await
        .expect("open snapshot db");

    let snap_feed = snap_db
        .get_feed(feed.id)
        .await
        .expect("get feed")
        .expect("feed exists in backup");
    assert_eq!(snap_feed.title, "Hacker News");
    assert_eq!(snap_feed.health_status, FeedHealthStatus::Backoff);
    assert_eq!(snap_feed.consecutive_failures, 3);

    let snap_allowlist: Vec<String> = snap_db
        .get_setting_typed(SETTING_SSRF_ALLOWLIST)
        .await
        .expect("read setting")
        .expect("allowlist exists");
    assert_eq!(snap_allowlist, allowlist);

    let snap_tok = snap_db
        .get_mcp_token_by_hash(&mcp_hash)
        .await
        .expect("get mcp token")
        .expect("token exists");
    assert_eq!(snap_tok.id, created_tok.id);
    assert_eq!(snap_tok.scope, McpTokenScope::Readonly);

    assert!(
        snap_db
            .get_valid_session(&sess_hash, 1_800_000_000)
            .await
            .expect("valid session")
            .is_some()
    );
    assert!(
        snap_db
            .get_valid_session(&sess_hash, 1_950_000_000)
            .await
            .expect("expired session")
            .is_none()
    );

    let overview = snap_db.get_overview_snapshot().await.expect("overview");
    assert_eq!(overview.feeds_backoff, 1);

    snap_db.close().await;
    db.close().await;
}

#[tokio::test]
async fn migrate_channels_to_v2_splits_merges_repoints_creates_backup_and_is_idempotent() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("feedcourier.db");
    let key = MasterKey::generate();
    let db = Database::connect(&db_path, 2).await.expect("connect db");

    // Seed pre-v0.2.0 legacy encrypted configs: two Telegram rows sharing the same bot_token
    // plus one SMTP row, with legacy routes & tasks (`destination_id IS NULL`).
    let legacy_tg_1 = LegacyChannelConfig::Telegram {
        bot_token: "777888999:LEGACY_SHARED_TOKEN".to_string(),
        chat_id: "-100111".to_string(),
        message_thread_id: None,
        api_base_url: None,
    };
    let legacy_tg_2 = LegacyChannelConfig::Telegram {
        bot_token: "777888999:LEGACY_SHARED_TOKEN".to_string(),
        chat_id: "-100222".to_string(),
        message_thread_id: Some(99),
        api_base_url: None,
    };
    let legacy_smtp = LegacyChannelConfig::Smtp {
        host: "smtp.example.com".to_string(),
        port: 587,
        username: Some("news@example.com".to_string()),
        password: Some("pw".to_string()),
        security: SmtpSecurity::StartTls,
        from_address: "news@example.com".to_string(),
        to_addresses: vec!["reader@example.com".to_string()],
        reply_to: Some("reply@example.com".to_string()),
    };

    let (tg_acct, _) = legacy_tg_1.clone().into_split();
    let (smtp_acct, _) = legacy_smtp.clone().into_split();

    let ch_tg1 = db
        .create_channel(&NewChannel {
            name: "News Channel".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: key.encrypt_json(&legacy_tg_1).expect("enc tg1"),
            credential_group_key: tg_acct.credential_group_key(),
            capabilities_json: r#"{"supports_rich_message":true,"bot_username":"fc_bot"}"#
                .to_string(),
            min_interval_secs: 5,
            jitter_max_secs: 2,
            hourly_quota: Some(20),
            daily_quota: Some(100),
            use_proxy: false,
            enabled: true,
        })
        .await
        .expect("ch_tg1");

    let ch_tg2 = db
        .create_channel(&NewChannel {
            name: "Topic Alerts".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: key.encrypt_json(&legacy_tg_2).expect("enc tg2"),
            credential_group_key: tg_acct.credential_group_key(),
            capabilities_json: "{}".to_string(),
            min_interval_secs: 15,
            jitter_max_secs: 8,
            hourly_quota: Some(10),
            daily_quota: None,
            use_proxy: true,
            enabled: false,
        })
        .await
        .expect("ch_tg2");
    db.set_channel_cooldown(ch_tg2.id, 1_800_000_000)
        .await
        .expect("cooldown");

    let ch_smtp = db
        .create_channel(&NewChannel {
            name: "Daily Newsletter".to_string(),
            kind: ChannelKind::Smtp,
            encrypted_config: key.encrypt_json(&legacy_smtp).expect("enc smtp"),
            credential_group_key: smtp_acct.credential_group_key(),
            capabilities_json: "{}".to_string(),
            min_interval_secs: 10,
            jitter_max_secs: 4,
            hourly_quota: None,
            daily_quota: Some(50),
            use_proxy: false,
            enabled: true,
        })
        .await
        .expect("ch_smtp");

    let feed = db
        .create_feed(&NewFeed::new("https://example.com/rss.xml"))
        .await
        .expect("feed");
    let entry = match db
        .insert_entry_if_new(&NewEntry {
            feed_id: feed.id,
            fingerprint_sha256: sample_fingerprint("mig-entry-1"),
            published_at: Some(1_700_000_000),
            discovered_at: 1_700_000_000,
            title: Some("Migration Article".to_string()),
            canonical_url: Some("https://example.com/mig-1".to_string()),
            author: None,
            content_html: Some("<p>Body</p>".to_string()),
            first_sentence: None,
            summary_text: None,
            media: vec![],
        })
        .await
        .expect("entry")
    {
        EntryInsertOutcome::Inserted(e) => *e,
        EntryInsertOutcome::Duplicate { .. } => unreachable!(),
    };

    // Insert legacy routes & tasks with `destination_id = NULL` (exactly as SQLite 0002 migration leaves them).
    let (r_tg1_id,): (i64,) = sqlx::query_as(
        "INSERT INTO routes (name, feed_ids_json, match_tags_json, channel_id, destination_id, include_keywords_json, exclude_keywords_json, options_json, enabled, created_at, updated_at) VALUES ('R-TG1', '[]', '[]', ?1, NULL, '[]', '[]', '{}', 1, 100, 100) RETURNING id",
    )
    .bind(ch_tg1.id)
    .fetch_one(db.write_pool())
    .await
    .expect("r_tg1");

    let (r_tg2_id,): (i64,) = sqlx::query_as(
        "INSERT INTO routes (name, feed_ids_json, match_tags_json, channel_id, destination_id, include_keywords_json, exclude_keywords_json, options_json, enabled, created_at, updated_at) VALUES ('R-TG2', '[]', '[]', ?1, NULL, '[]', '[]', '{}', 1, 100, 100) RETURNING id",
    )
    .bind(ch_tg2.id)
    .fetch_one(db.write_pool())
    .await
    .expect("r_tg2");

    let (r_smtp_id,): (i64,) = sqlx::query_as(
        "INSERT INTO routes (name, feed_ids_json, match_tags_json, channel_id, destination_id, include_keywords_json, exclude_keywords_json, options_json, enabled, created_at, updated_at) VALUES ('R-SMTP', '[]', '[]', ?1, NULL, '[]', '[]', '{}', 1, 100, 100) RETURNING id",
    )
    .bind(ch_smtp.id)
    .fetch_one(db.write_pool())
    .await
    .expect("r_smtp");

    let (t_delivered_id,): (i64,) = sqlx::query_as(
        "INSERT INTO delivery_tasks (route_id, channel_id, destination_id, entry_id, status, attempt_count, next_attempt_at, completed_at, created_at) VALUES (?1, ?2, NULL, ?3, 'delivered', 1, 100, 120, 100) RETURNING id",
    )
    .bind(r_tg2_id)
    .bind(ch_tg2.id)
    .bind(entry.id)
    .fetch_one(db.write_pool())
    .await
    .expect("t_delivered");

    let (t_dead_id,): (i64,) = sqlx::query_as(
        "INSERT INTO delivery_tasks (route_id, channel_id, destination_id, entry_id, status, attempt_count, next_attempt_at, created_at) VALUES (?1, ?2, NULL, ?3, 'dead_letter', 6, 100, 100) RETURNING id",
    )
    .bind(r_smtp_id)
    .bind(ch_smtp.id)
    .bind(entry.id)
    .fetch_one(db.write_pool())
    .await
    .expect("t_dead");

    // Run automatic atomic v0.2.0 migration!
    let report = db
        .migrate_channels_to_v2(&key)
        .await
        .expect("migrate to v2");
    assert!(report.migrated);
    assert_eq!(report.legacy_channels_scanned, 3);
    assert_eq!(report.accounts_surviving, 2);
    assert_eq!(report.accounts_merged, 1);
    assert_eq!(report.destinations_created, 3);

    // 1. Pre-migration backup exists and preserves all 3 original legacy channel rows intact.
    let backup_path = report.backup_path.expect("backup_path");
    assert_eq!(backup_path, tmp.path().join("pre-v0.2.0-backup.db"));
    assert!(backup_path.exists());
    let backup_db = Database::connect(&backup_path, 1)
        .await
        .expect("open backup");
    assert_eq!(backup_db.list_channels().await.unwrap().len(), 3);
    assert!(backup_db.list_destinations().await.unwrap().is_empty());
    backup_db.close().await;

    // 2. Merged Telegram account aggregates pacing/quotas/proxy/cooldown ONLY from enabled rows
    //    (so disabled `ch_tg2` does NOT drag down `hourly_quota` or flip `use_proxy`), and picks `@bot_username`.
    let channels = db.list_channels().await.expect("list channels");
    assert_eq!(channels.len(), 2);

    let tg_after = db
        .get_channel(ch_tg1.id)
        .await
        .unwrap()
        .expect("tg surviving");
    assert!(
        db.get_channel(ch_tg2.id).await.unwrap().is_none(),
        "duplicate tg row deleted"
    );
    assert_eq!(tg_after.name, "@fc_bot");
    assert_eq!(tg_after.min_interval_secs, 5);
    assert_eq!(tg_after.jitter_max_secs, 2);
    assert_eq!(tg_after.hourly_quota, Some(20));
    assert_eq!(tg_after.daily_quota, Some(100));
    assert!(!tg_after.use_proxy);
    assert!(tg_after.enabled);
    assert_eq!(tg_after.cooldown_until, None);
    let dec_tg_acct: ChannelConfig = key
        .decrypt_json(&tg_after.encrypted_config)
        .expect("v2 tg cfg");
    assert_eq!(dec_tg_acct.kind(), ChannelKind::Telegram);

    let tg_dests = db.list_destinations_for_channel(ch_tg1.id).await.unwrap();
    assert_eq!(tg_dests.len(), 2);
    assert_eq!(tg_dests[0].name, "News Channel");
    assert!(tg_dests[0].enabled);
    assert_eq!(tg_dests[1].name, "Topic Alerts");
    assert!(!tg_dests[1].enabled);
    let dec_d2: DestinationConfig = key
        .decrypt_json(&tg_dests[1].encrypted_config)
        .expect("dest2");
    assert_eq!(dec_d2.view()["chat_id"], "-100222");
    assert_eq!(dec_d2.view()["message_thread_id"], 99);

    // 3. SMTP account auto-named from `from_address` with destination preserving legacy name.
    let smtp_after = db.get_channel(ch_smtp.id).await.unwrap().expect("smtp");
    assert_eq!(smtp_after.name, "news@example.com");
    let smtp_dests = db.list_destinations_for_channel(ch_smtp.id).await.unwrap();
    assert_eq!(smtp_dests.len(), 1);
    assert_eq!(smtp_dests[0].name, "Daily Newsletter");

    // 4. All routes and historical/dead_letter tasks repointed to surviving accounts & new destinations.
    let r1 = db.get_route(r_tg1_id).await.unwrap().unwrap();
    let r2 = db.get_route(r_tg2_id).await.unwrap().unwrap();
    let r3 = db.get_route(r_smtp_id).await.unwrap().unwrap();
    assert_eq!(r1.channel_id, ch_tg1.id);
    assert_eq!(r1.destination_id, tg_dests[0].id);
    assert_eq!(r2.channel_id, ch_tg1.id);
    assert_eq!(r2.destination_id, tg_dests[1].id);
    assert_eq!(r3.channel_id, ch_smtp.id);
    assert_eq!(r3.destination_id, smtp_dests[0].id);

    let t1 = db.get_delivery_task(t_delivered_id).await.unwrap().unwrap();
    assert_eq!(t1.channel_id, ch_tg1.id);
    assert_eq!(t1.destination_id, tg_dests[1].id);
    assert_eq!(t1.status, DeliveryTaskStatus::Delivered);

    let t2 = db.get_delivery_task(t_dead_id).await.unwrap().unwrap();
    assert_eq!(t2.channel_id, ch_smtp.id);
    assert_eq!(t2.destination_id, smtp_dests[0].id);
    assert_eq!(t2.status, DeliveryTaskStatus::DeadLetter);

    // 5. Version marker persisted & second invocation is a pure no-op.
    assert_eq!(
        db.get_setting_typed::<i64>(SETTING_CHANNEL_MODEL_VERSION)
            .await
            .unwrap(),
        Some(CHANNEL_MODEL_VERSION_V2)
    );
    let second = db.migrate_channels_to_v2(&key).await.expect("idempotent");
    assert!(!second.migrated);
    assert_eq!(second.destinations_created, 0);

    db.close().await;
}

#[tokio::test]
async fn migrate_channels_to_v2_smtp_strict_merge_pre_ddl_backup_no_overwrite_and_sidecar_cleanup()
{
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("legacy_v016.db");
    let key = MasterKey::generate();

    // 1. Construct a genuine v0.1.x database containing ONLY `0001_init.sql` (no `0002` migration)
    //    with 4 legacy SMTP channels:
    //    - A & B: SendGrid-style shared `username="apikey"` with DIFFERENT passwords -> MUST NOT merge!
    //    - C: identical credentials to A, DIFFERENT `from_address` -> MUST NOT merge!
    //    - D: all 6 fields identical to A, `enabled = false`, stricter quota + `use_proxy = true`
    //         -> MERGES into A without lowering A's quota or flipping A's `use_proxy`!
    {
        let opts = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .foreign_keys(true);
        let raw_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .expect("raw sqlite");

        sqlx::raw_sql(include_str!("../migrations/0001_init.sql"))
            .execute(&raw_pool)
            .await
            .expect("apply 0001");

        // Record migration 1 exactly as sqlx::migrate does so `Database::connect` detects v0.1.x.
        let m1 = &feedcourier::db::MIGRATOR.migrations[0];
        sqlx::query(
            r#"
            CREATE TABLE _sqlx_migrations (
                version BIGINT PRIMARY KEY,
                description TEXT NOT NULL,
                installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                success BOOLEAN NOT NULL,
                checksum BLOB NOT NULL,
                execution_time BIGINT NOT NULL
            )
            "#,
        )
        .execute(&raw_pool)
        .await
        .expect("create _sqlx_migrations");
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (?1, ?2, 1, ?3, 1)",
        )
        .bind(m1.version)
        .bind(m1.description.as_ref())
        .bind(m1.checksum.as_ref())
        .execute(&raw_pool)
        .await
        .expect("insert m1");

        let smtp_a = LegacyChannelConfig::Smtp {
            host: "smtp.sendgrid.net".to_string(),
            port: 587,
            username: Some("apikey".to_string()),
            password: Some("SG.key_alpha".to_string()),
            security: SmtpSecurity::StartTls,
            from_address: "alerts@alpha.example.com".to_string(),
            to_addresses: vec!["one@example.com".to_string()],
            reply_to: None,
        };
        let smtp_b = LegacyChannelConfig::Smtp {
            host: "smtp.sendgrid.net".to_string(),
            port: 587,
            username: Some("apikey".to_string()),
            password: Some("SG.key_beta".to_string()),
            security: SmtpSecurity::StartTls,
            from_address: "alerts@alpha.example.com".to_string(),
            to_addresses: vec!["two@example.com".to_string()],
            reply_to: None,
        };
        let smtp_c = LegacyChannelConfig::Smtp {
            host: "smtp.sendgrid.net".to_string(),
            port: 587,
            username: Some("apikey".to_string()),
            password: Some("SG.key_alpha".to_string()),
            security: SmtpSecurity::StartTls,
            from_address: "digest@alpha.example.com".to_string(),
            to_addresses: vec!["three@example.com".to_string()],
            reply_to: None,
        };
        let smtp_d = LegacyChannelConfig::Smtp {
            host: "smtp.sendgrid.net".to_string(),
            port: 587,
            username: Some("apikey".to_string()),
            password: Some("SG.key_alpha".to_string()),
            security: SmtpSecurity::StartTls,
            from_address: "alerts@alpha.example.com".to_string(),
            to_addresses: vec!["four@example.com".to_string()],
            reply_to: None,
        };

        for (name, cfg, hq, use_proxy, enabled) in [
            ("SG Alpha", &smtp_a, Some(50i64), false, true),
            ("SG Beta", &smtp_b, Some(50i64), false, true),
            ("SG Different From", &smtp_c, Some(50i64), false, true),
            ("SG Alpha Disabled", &smtp_d, Some(5i64), true, false),
        ] {
            sqlx::query(
                "INSERT INTO channels (name, kind, encrypted_config, credential_group_key, capabilities_json, min_interval_secs, jitter_max_secs, hourly_quota, daily_quota, use_proxy, enabled, created_at, updated_at) VALUES (?1, 'smtp', ?2, 'legacy_shared_key', '{}', 10, 5, ?3, NULL, ?4, ?5, 1000, 1000)",
            )
            .bind(name)
            .bind(key.encrypt_json(cfg).expect("enc"))
            .bind(hq)
            .bind(use_proxy)
            .bind(enabled)
            .execute(&raw_pool)
            .await
            .expect("insert legacy smtp");
        }
        raw_pool.close().await;
    }

    // 2. Pre-create a sentinel `pre-v0.2.0-backup.db` so we verify existing backups are NEVER clobbered!
    let sentinel_path = tmp.path().join("pre-v0.2.0-backup.db");
    std::fs::write(&sentinel_path, b"DO_NOT_OVERWRITE_SENTINEL").expect("write sentinel");

    // 3. Connect v0.2.0 Database: must take a TRUE pre-DDL backup BEFORE running migration 0002,
    //    using a timestamped filename because `pre-v0.2.0-backup.db` already exists!
    let db = Database::connect(&db_path, 2)
        .await
        .expect("connect v0.2.0");
    assert_eq!(
        std::fs::read(&sentinel_path).expect("read sentinel"),
        b"DO_NOT_OVERWRITE_SENTINEL",
        "existing pre-v0.2.0-backup.db must never be overwritten"
    );
    let pre_ddl_backup = db
        .pre_v2_backup_path()
        .expect("true pre-DDL backup must be created before migration 0002")
        .to_path_buf();
    assert_ne!(pre_ddl_backup, sentinel_path);
    assert!(pre_ddl_backup.exists());

    // Verify the pre-DDL backup has ONLY migration 1 and NO `channel_destinations` table (pure v0.1.x!).
    {
        let b_opts = SqliteConnectOptions::new()
            .filename(&pre_ddl_backup)
            .read_only(true);
        let b_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(b_opts)
            .await
            .expect("open pre-ddl backup");
        let (v2_count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 2")
                .fetch_one(&b_pool)
                .await
                .expect("query migrations");
        assert_eq!(
            v2_count, 0,
            "pre-DDL backup must not contain migration 0002"
        );
        let (has_dest_tbl,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'channel_destinations'",
        )
        .fetch_one(&b_pool)
        .await
        .expect("query sqlite_master");
        assert_eq!(
            has_dest_tbl, 0,
            "pre-DDL backup must be directly compatible with v0.1.6 schema"
        );
        b_pool.close().await;
    }

    // 4. Run Rust v2 channel migration: must reuse `pre_ddl_backup`, merge ONLY A+D (4 -> 3 accounts),
    //    isolate password-salted `credential_group_key`, and ignore disabled D's quota/proxy!
    let report = db.migrate_channels_to_v2(&key).await.expect("migrate");
    assert!(report.migrated);
    assert_eq!(report.legacy_channels_scanned, 4);
    assert_eq!(report.accounts_surviving, 3);
    assert_eq!(report.accounts_merged, 1);
    assert_eq!(report.destinations_created, 4);
    assert_eq!(
        report.backup_path.as_deref(),
        Some(pre_ddl_backup.as_path())
    );

    let channels = db.list_channels().await.expect("channels");
    assert_eq!(channels.len(), 3);
    // A & B have different passwords -> distinct credential_group_key!
    assert_ne!(
        channels[0].credential_group_key, channels[1].credential_group_key,
        "SendGrid accounts with distinct passwords must have distinct credential_group_key"
    );
    // A absorbed disabled D -> keeps A's enabled quota (50) and use_proxy (false)!
    assert_eq!(channels[0].hourly_quota, Some(50));
    assert!(!channels[0].use_proxy);
    let a_dests = db
        .list_destinations_for_channel(channels[0].id)
        .await
        .unwrap();
    assert_eq!(a_dests.len(), 2);
    assert!(a_dests[0].enabled);
    assert!(!a_dests[1].enabled);

    // 5. Verify `vacuum_into` removes stale companion `-wal` and `-shm` sidecar files.
    let snap_target = tmp.path().join("clean-snap.db");
    let stale_wal = tmp.path().join("clean-snap.db-wal");
    let stale_shm = tmp.path().join("clean-snap.db-shm");
    std::fs::write(&snap_target, b"old").unwrap();
    std::fs::write(&stale_wal, b"stale wal").unwrap();
    std::fs::write(&stale_shm, b"stale shm").unwrap();
    db.vacuum_into(&snap_target).await.expect("vacuum_into");
    assert!(snap_target.exists());
    assert!(!stale_wal.exists(), "stale -wal sidecar must be removed");
    assert!(!stale_shm.exists(), "stale -shm sidecar must be removed");

    db.close().await;
}

#[tokio::test]
async fn r2_06_pre_v3_ddl_backup_skips_stale_sidecar_filenames_and_leaves_clean_snapshot() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("feedcourier.db");
    let key = MasterKey::from_bytes([0x5a; 32]);

    // Simulate a pre-v0.3.0 (v0.2.x) database with migrations 1 + 2 applied and 1 destination row.
    {
        let opts = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .expect("open v2 db");

        sqlx::query(
            r#"
            CREATE TABLE _sqlx_migrations (
                version BIGINT PRIMARY KEY,
                description TEXT NOT NULL,
                installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                success BOOLEAN NOT NULL,
                checksum BLOB NOT NULL,
                execution_time BIGINT NOT NULL
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();

        for m in feedcourier::db::MIGRATOR.iter().filter(|m| m.version <= 2) {
            sqlx::raw_sql(m.sql.clone()).execute(&pool).await.unwrap();
            sqlx::query(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (?1, ?2, 1, ?3, 1)",
            )
            .bind(m.version)
            .bind(m.description.as_ref())
            .bind(m.checksum.as_ref())
            .execute(&pool)
            .await
            .unwrap();
        }

        let smtp_cfg = ChannelConfig::Smtp(SmtpChannelConfig {
            host: "smtp.legacy.example.com".to_string(),
            port: 587,
            username: None,
            password: None,
            security: SmtpSecurity::StartTls,
            from_address: "alerts@legacy.example.com".to_string(),
            sender_identity: None,
        });
        let dest_cfg = DestinationConfig::Smtp(SmtpDestinationConfig {
            to_addresses: vec!["legacy@example.org".to_string()],
            reply_to: None,
        });
        sqlx::query(
            "INSERT INTO channels (id, name, kind, encrypted_config, credential_group_key, capabilities_json, enabled) VALUES (1, 'Legacy SMTP', 'smtp', ?1, ?2, '{}', 1)",
        )
        .bind(key.encrypt_json(&smtp_cfg).unwrap())
        .bind(smtp_cfg.credential_group_key())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO channel_destinations (id, channel_id, name, encrypted_config, enabled) VALUES (10, 1, 'Legacy Dest', ?1, 1)",
        )
        .bind(key.encrypt_json(&dest_cfg).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    // Plant ONLY a stale `-wal` sidecar for the default `pre-v0.3.0-backup.db` filename (no main file!).
    // R2-06 requires `choose_pre_ddl_backup_path` to treat it as occupied and pick a fresh timestamped path.
    let occupied_default = tmp.path().join("pre-v0.3.0-backup.db");
    let orphan_wal = tmp.path().join("pre-v0.3.0-backup.db-wal");
    std::fs::write(&orphan_wal, b"orphan wal sidecar").unwrap();

    let db = Database::connect(&db_path, 4).await.expect("upgrade to v3");
    let backup = db
        .pre_v3_backup_path()
        .expect("pre-v0.3.0 DDL backup must be created")
        .to_path_buf();
    assert_ne!(
        backup, occupied_default,
        "R2-06: must skip default backup filename when stale -wal sidecar exists"
    );
    assert!(backup.exists(), "created pre-v0.3.0 backup file must exist");

    let backup_wal = format!("{}-wal", backup.display());
    let backup_shm = format!("{}-shm", backup.display());
    assert!(
        !std::path::Path::new(&backup_wal).exists() && !std::path::Path::new(&backup_shm).exists(),
        "R2-06: pre-v0.3.0 backup must leave zero -wal/-shm sidecar files"
    );

    // Verify backup is pure v0.2.x (no migration 3, no plugins table).
    {
        let b_opts = SqliteConnectOptions::new()
            .filename(&backup)
            .read_only(true);
        let b_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(b_opts)
            .await
            .unwrap();
        let (v3_count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 3")
                .fetch_one(&b_pool)
                .await
                .unwrap();
        assert_eq!(v3_count, 0);
        b_pool.close().await;
    }

    db.close().await;
}

#[tokio::test]
async fn dead_letter_blocks_payload_gc_until_ignored_or_deleted_and_exposes_rss_metadata() {
    let tmp = TempDir::new().expect("tempdir");
    let db = Database::connect(&tmp.path().join("dl.db"), 4)
        .await
        .expect("connect");

    let feed = db
        .create_feed(&NewFeed {
            url: "https://bsky.example.com/rss".to_string(),
            title: "Bluesky Feed".to_string(),
            site_url: Some("https://bsky.example.com".to_string()),
            favicon_url: None,
            tags: vec![],
            poll_interval_secs: 900,
            fetch_full_content: false,
            use_proxy: false,
            silent_init: false,
            next_poll_at: None,
        })
        .await
        .unwrap();

    let key = MasterKey::generate();
    let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "123:dl_test".to_string(),
        api_base_url: None,
    });
    let ch = db
        .create_channel(&NewChannel {
            name: "TG".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: key.encrypt_json(&cfg).unwrap(),
            credential_group_key: cfg.credential_group_key(),
            capabilities_json: "{}".to_string(),
            min_interval_secs: 0,
            jitter_max_secs: 0,
            hourly_quota: None,
            daily_quota: None,
            use_proxy: false,
            enabled: true,
        })
        .await
        .unwrap();
    let dest = db
        .create_destination(&NewDestination {
            channel_id: ch.id,
            name: "Chat".to_string(),
            encrypted_config: key
                .encrypt_json(&DestinationConfig::Telegram(TelegramDestinationConfig {
                    chat_id: "12345".to_string(),
                    message_thread_id: None,
                }))
                .unwrap(),
            enabled: true,
        })
        .await
        .unwrap();
    let route = db
        .create_route(&NewRoute {
            name: "R".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch.id,
            destination_id: dest.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions::default(),
            enabled: true,
        })
        .await
        .unwrap();

    let now = 2_000_000_000i64;
    let retention_secs = 3600i64;
    let old_ts = now - 10_000;

    let make_entry = |slug: &str| NewEntry {
        feed_id: feed.id,
        fingerprint_sha256: sha256_hex(slug.as_bytes()),
        published_at: Some(old_ts - 60),
        discovered_at: old_ts,
        title: Some(format!("Title {slug}")),
        canonical_url: Some(format!("https://bsky.example.com/post/{slug}")),
        author: Some("Arif Hasan".to_string()),
        content_html: Some(format!("<p>Body {slug}</p>")),
        first_sentence: Some(format!("Body {slug}")),
        summary_text: Some(format!("Summary {slug}")),
        media: vec![MediaAttachment {
            url: format!("https://video.example.com/{slug}/playlist.m3u8"),
            mime_type: Some("application/x-mpegURL".to_string()),
            kind: MediaAttachmentKind::Video,
            length_bytes: None,
            caption: None,
            poster_url: Some(format!("https://video.example.com/{slug}/thumb.jpg")),
        }],
    };

    let EntryInsertOutcome::Inserted(e1) =
        db.insert_entry_if_new(&make_entry("dl-1")).await.unwrap()
    else {
        panic!("expected e1 insert");
    };
    let EntryInsertOutcome::Inserted(e2) =
        db.insert_entry_if_new(&make_entry("dl-2")).await.unwrap()
    else {
        panic!("expected e2 insert");
    };

    let t1 = db
        .enqueue_delivery_task(route.id, ch.id, dest.id, e1.id, old_ts)
        .await
        .unwrap()
        .unwrap();
    let t2 = db
        .enqueue_delivery_task(route.id, ch.id, dest.id, e2.id, old_ts)
        .await
        .unwrap()
        .unwrap();

    db.mark_task_dead_letter(t1.id, old_ts + 10, Some(400), None, "permanent fail 1")
        .await
        .unwrap();
    db.mark_task_dead_letter(t2.id, old_ts + 10, Some(400), None, "permanent fail 2")
        .await
        .unwrap();

    // Unresolved dead_letter tasks MUST protect entry payloads from GC past retention_secs.
    let purged_while_dead = db
        .purge_expired_entry_payloads(now, retention_secs)
        .await
        .unwrap();
    assert_eq!(
        purged_while_dead, 0,
        "unresolved dead_letter tasks must block entry payload GC"
    );

    // Inspect RSS metadata via get_task_entry_inspection.
    let insp = db
        .get_task_entry_inspection(t1.id)
        .await
        .unwrap()
        .expect("task entry inspection");
    assert_eq!(insp.title.as_deref(), Some("Title dl-1"));
    assert_eq!(insp.author.as_deref(), Some("Arif Hasan"));
    assert_eq!(insp.feed_url, "https://bsky.example.com/rss");
    assert_eq!(insp.media().len(), 1);
    assert_eq!(
        insp.media()[0].poster_url.as_deref(),
        Some("https://video.example.com/dl-1/thumb.jpg")
    );

    // Ignore t1 -> status becomes Ignored, overview tracks it separately from dead_letter, and GC now reclaims e1!
    let ignored = db.ignore_tasks_by_ids(&[t1.id], now).await.unwrap();
    assert_eq!(ignored, 1);
    let snap = db.get_overview_snapshot().await.unwrap();
    assert_eq!(snap.tasks_dead_letter, 1);
    assert_eq!(snap.tasks_ignored, 1);

    let purged_after_ignore = db
        .purge_expired_entry_payloads(now + 10, retention_secs)
        .await
        .unwrap();
    assert_eq!(purged_after_ignore, 1);
    assert!(db.get_entry(e1.id).await.unwrap().unwrap().is_purged());
    assert!(!db.get_entry(e2.id).await.unwrap().unwrap().is_purged());

    // Delete t2 -> task row removed, GC now reclaims e2, and re-ingesting dl-2 still hits permanent fingerprint!
    let deleted = db.delete_tasks_by_ids(&[t2.id]).await.unwrap();
    assert_eq!(deleted, 1);
    assert!(db.get_delivery_task(t2.id).await.unwrap().is_none());
    let purged_after_delete = db
        .purge_expired_entry_payloads(now + 20, retention_secs)
        .await
        .unwrap();
    assert_eq!(purged_after_delete, 1);
    assert!(matches!(
        db.insert_entry_if_new(&make_entry("dl-2")).await.unwrap(),
        EntryInsertOutcome::Duplicate { existing_id } if existing_id == e2.id
    ));

    db.close().await;
}

#[tokio::test]
async fn migration_0005_preserves_delivery_tasks_sequence_and_captures_pre_v0_3_3_backup() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("feedcourier.db");
    let key = MasterKey::from_bytes([0x6b; 32]);

    // 1. Build a genuine v0.3.2 database (migrations 1..=4 applied) with 2 delivery_tasks,
    //    then delete the tail task (id = 2) so `sqlite_sequence` sits ahead of `MAX(id)`.
    {
        let opts = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .expect("open v4 db");

        sqlx::query(
            r#"
            CREATE TABLE _sqlx_migrations (
                version BIGINT PRIMARY KEY,
                description TEXT NOT NULL,
                installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                success BOOLEAN NOT NULL,
                checksum BLOB NOT NULL,
                execution_time BIGINT NOT NULL
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();

        for m in feedcourier::db::MIGRATOR.iter().filter(|m| m.version <= 4) {
            sqlx::raw_sql(m.sql.clone()).execute(&pool).await.unwrap();
            sqlx::query(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (?1, ?2, 1, ?3, 1)",
            )
            .bind(m.version)
            .bind(m.description.as_ref())
            .bind(m.checksum.as_ref())
            .execute(&pool)
            .await
            .unwrap();
        }

        let tg_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
            bot_token: "123456:pre_v5_token".to_string(),
            api_base_url: None,
        });
        let dest_cfg = DestinationConfig::Telegram(TelegramDestinationConfig {
            chat_id: "-100123456".to_string(),
            message_thread_id: None,
        });
        sqlx::query(
            "INSERT INTO feeds (url, title) VALUES ('https://pre-v5.example.com/rss', 'Pre-v5 Feed')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO channels (name, kind, encrypted_config, credential_group_key, capabilities_json, enabled) VALUES ('TG', 'telegram', ?1, ?2, '{}', 1)",
        )
        .bind(key.encrypt_json(&tg_cfg).unwrap())
        .bind(tg_cfg.credential_group_key())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO channel_destinations (channel_id, name, encrypted_config, enabled) VALUES (1, 'Chat', ?1, 1)",
        )
        .bind(key.encrypt_json(&dest_cfg).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO routes (name, feed_ids_json, match_tags_json, channel_id, destination_id, enabled) VALUES ('R', '[1]', '[]', 1, 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        for idx in 1..=2 {
            sqlx::query(
                "INSERT INTO entries (feed_id, fingerprint_sha256, discovered_at, title) VALUES (1, ?1, 1700000000, ?2)",
            )
            .bind(sample_fingerprint(&format!("pre-v5-entry-{idx}")))
            .bind(format!("Entry {idx}"))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO delivery_tasks (route_id, channel_id, destination_id, entry_id, status) VALUES (1, 1, 1, ?1, 'dead_letter')",
            )
            .bind(idx)
            .execute(&pool)
            .await
            .unwrap();
        }
        // Delete tail task #2 so MAX(id) == 1 while sqlite_sequence.seq == 2.
        sqlx::query("DELETE FROM delivery_tasks WHERE id = 2")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    // 2. Connect Database: triggers pre-v0.3.3 backup AND applies migration 0005.
    let db = Database::connect(&db_path, 4)
        .await
        .expect("upgrade v4 -> v5");

    let backup = db
        .pre_v5_backup_path()
        .expect("pre-v0.3.3 DDL backup must be created before migration 0005")
        .to_path_buf();
    assert!(backup.exists(), "pre-v0.3.3 backup file must exist");
    assert!(
        backup
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("pre-v0.3.3-backup")),
        "unexpected backup filename: {}",
        backup.display()
    );
    assert!(
        !std::path::Path::new(&format!("{}-wal", backup.display())).exists()
            && !std::path::Path::new(&format!("{}-shm", backup.display())).exists(),
        "pre-v0.3.3 backup must leave zero -wal/-shm sidecars"
    );

    // Verify backup does NOT have migration 5 applied.
    {
        let b_opts = SqliteConnectOptions::new()
            .filename(&backup)
            .read_only(true);
        let b_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(b_opts)
            .await
            .unwrap();
        let (v5_count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 5")
                .fetch_one(&b_pool)
                .await
                .unwrap();
        assert_eq!(v5_count, 0, "pre-v0.3.3 backup must remain on v4 schema");
        b_pool.close().await;
    }

    // 3. Verify `delivery_tasks` autoincrement watermark was preserved: inserting a new task must
    //    receive `id == 3` (> 2), NEVER reusing deleted tail task `id == 2`!
    let EntryInsertOutcome::Inserted(e3) = db
        .insert_entry_if_new(&NewEntry {
            feed_id: 1,
            fingerprint_sha256: sample_fingerprint("post-v5-entry-3"),
            published_at: Some(1_700_000_100),
            discovered_at: 1_700_000_100,
            title: Some("Entry 3".to_string()),
            canonical_url: None,
            author: None,
            content_html: Some("<p>New</p>".to_string()),
            first_sentence: None,
            summary_text: None,
            media: vec![],
        })
        .await
        .unwrap()
    else {
        panic!("expected e3 insert");
    };
    let t3 = db
        .enqueue_delivery_task(1, 1, 1, e3.id, 1_700_000_100)
        .await
        .unwrap()
        .unwrap();
    assert!(
        t3.id > 2,
        "deleted tail delivery_tasks id=2 must NEVER be reused after migration 0005 rebuild, got {}",
        t3.id
    );

    // Surviving task #1 can now transition cleanly to `ignored`.
    assert_eq!(
        db.ignore_tasks_by_ids(&[1], 1_700_000_200).await.unwrap(),
        1
    );

    db.close().await;
}

#[tokio::test]
async fn list_delivery_task_details_uses_status_id_composite_index_without_temp_btree() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("tasks_index.db");
    let db = Database::connect(&db_path, 2).await.expect("connect db");

    let feed = db
        .create_feed(&NewFeed::new("https://example.com/rss.xml"))
        .await
        .expect("create feed");
    let channel = db
        .create_channel(&NewChannel {
            name: "Index Channel".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: vec![1, 2, 3],
            credential_group_key: "tg_idx_group".to_string(),
            capabilities_json: "{}".to_string(),
            min_interval_secs: 5,
            jitter_max_secs: 0,
            hourly_quota: None,
            daily_quota: None,
            use_proxy: false,
            enabled: true,
        })
        .await
        .expect("create channel");
    let dest = db
        .create_destination(&NewDestination {
            channel_id: channel.id,
            name: "Index Dest".to_string(),
            encrypted_config: vec![4, 5, 6],
            enabled: true,
        })
        .await
        .expect("create dest");
    let route = db
        .create_route(&NewRoute {
            name: "Index Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: channel.id,
            destination_id: dest.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions::default(),
            enabled: true,
        })
        .await
        .expect("create route");

    let mut delivered_ids = Vec::new();
    for idx in 1..=5 {
        let EntryInsertOutcome::Inserted(entry) = db
            .insert_entry_if_new(&NewEntry {
                feed_id: feed.id,
                fingerprint_sha256: sample_fingerprint(&format!("idx-task-entry-{idx}")),
                published_at: Some(1_700_000_000 + idx),
                discovered_at: 1_700_000_000 + idx,
                title: Some(format!("Task Entry {idx}")),
                canonical_url: None,
                author: None,
                content_html: Some("<p>body</p>".to_string()),
                first_sentence: None,
                summary_text: None,
                media: vec![],
            })
            .await
            .expect("insert entry")
        else {
            panic!("unexpected duplicate");
        };
        let task = db
            .enqueue_delivery_task(route.id, channel.id, dest.id, entry.id, 1_700_000_000 + idx)
            .await
            .unwrap()
            .unwrap();
        if idx <= 4 {
            db.mark_task_delivered(task.id, 1_700_000_100 + idx, Some(200), None, None)
                .await
                .unwrap();
            delivered_ids.push(task.id);
        }
    }

    // Verify EXPLAIN QUERY PLAN uses `idx_delivery_tasks_status_id` with zero temp B-tree sort.
    let plan_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        r#"
        EXPLAIN QUERY PLAN
        SELECT dt.id
        FROM delivery_tasks dt
        JOIN routes r ON r.id = dt.route_id
        JOIN channels c ON c.id = dt.channel_id
        JOIN channel_destinations cd ON cd.id = dt.destination_id
        JOIN entries e ON e.id = dt.entry_id
        WHERE dt.status = ?1
        ORDER BY dt.id DESC
        LIMIT ?2
        "#,
    )
    .bind(DeliveryTaskStatus::Delivered)
    .bind(2_i64)
    .fetch_all(db.read_pool())
    .await
    .expect("explain query plan");

    let details: Vec<&str> = plan_rows.iter().map(|r| r.3.as_str()).collect();
    assert!(
        details
            .iter()
            .any(|d| d.contains("idx_delivery_tasks_status_id")),
        "expected idx_delivery_tasks_status_id in query plan, got: {details:?}"
    );
    assert!(
        !details
            .iter()
            .any(|d| d.contains("USE TEMP B-TREE FOR ORDER BY")),
        "unexpected temp B-tree sort in query plan: {details:?}"
    );

    // Verify functional DESC ordering & pagination remain exact.
    let page = db
        .list_delivery_task_details(Some(DeliveryTaskStatus::Delivered), 2)
        .await
        .expect("list delivered tasks");
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].id, delivered_ids[3]);
    assert_eq!(page[1].id, delivered_ids[2]);

    db.close().await;
}

#[tokio::test]
async fn batch_plugin_link_cache_counts_and_smtp_summaries_handle_edge_cases_and_chunking() {
    use feedcourier::db::models::{SmtpRecipientStatus, SmtpRecipientSummary};

    let tmp = TempDir::new().expect("tempdir");
    let db = Database::connect(&tmp.path().join("batch_counts.db"), 4)
        .await
        .expect("connect db");
    let key = MasterKey::generate();

    // 1. Empty slices must return empty maps immediately without errors.
    assert!(
        db.count_plugin_link_cache_by_instances(&[])
            .await
            .expect("empty cache count")
            .is_empty()
    );
    assert!(
        db.get_smtp_recipient_summaries(&[])
            .await
            .expect("empty smtp summaries")
            .is_empty()
    );

    // 2. Plugin link cache batch counts: missing IDs, zero-row instances, duplicate IDs, and >500 chunking.
    db.ensure_plugin_row("link_rewrite_yourls", "1.0.0")
        .await
        .expect("ensure plugin row");
    let enc_inst_cfg = key.encrypt_json(&serde_json::json!({})).expect("encrypt");
    let inst_a = db
        .create_plugin_instance("link_rewrite_yourls", "Inst A", &enc_inst_cfg, true)
        .await
        .expect("inst A");
    let inst_b = db
        .create_plugin_instance("link_rewrite_yourls", "Inst B", &enc_inst_cfg, true)
        .await
        .expect("inst B");
    let inst_empty = db
        .create_plugin_instance("link_rewrite_yourls", "Inst Empty", &enc_inst_cfg, true)
        .await
        .expect("inst empty");

    db.put_plugin_link_cache_batch(
        inst_a.id,
        &[
            (
                sample_fingerprint("url-a1"),
                "https://sho.rt/a1".to_string(),
            ),
            (
                sample_fingerprint("url-a2"),
                "https://sho.rt/a2".to_string(),
            ),
            (
                sample_fingerprint("url-a3"),
                "https://sho.rt/a3".to_string(),
            ),
        ],
        1_700_000_000,
    )
    .await
    .expect("cache inst A");
    db.put_plugin_link_cache_batch(
        inst_b.id,
        &[(
            sample_fingerprint("url-b1"),
            "https://sho.rt/b1".to_string(),
        )],
        1_700_000_000,
    )
    .await
    .expect("cache inst B");

    // Build >500 IDs with inst_a in chunk 1, inst_b in chunk 2, plus duplicates and missing IDs.
    let mut cache_query_ids: Vec<i64> = vec![inst_a.id, inst_empty.id, 999_001];
    cache_query_ids.extend(10_000..10_520);
    cache_query_ids.push(inst_b.id);
    cache_query_ids.push(inst_a.id); // duplicate across chunk boundary
    assert!(cache_query_ids.len() > 500);

    let cache_counts = db
        .count_plugin_link_cache_by_instances(&cache_query_ids)
        .await
        .expect("batch cache counts");
    assert_eq!(cache_counts.get(&inst_a.id), Some(&3));
    assert_eq!(cache_counts.get(&inst_b.id), Some(&1));
    assert_eq!(cache_counts.get(&inst_empty.id), None);
    assert_eq!(cache_counts.get(&999_001), None);
    assert_eq!(cache_counts.len(), 2);

    // 3. SMTP recipient summaries: multi-status, missing IDs, zero-row dests, duplicates, and >500 chunking.
    let smtp_cfg = ChannelConfig::Smtp(SmtpChannelConfig {
        host: "smtp.example.com".to_string(),
        port: 587,
        security: SmtpSecurity::StartTls,
        username: Some("mailer@example.com".to_string()),
        password: Some("secret".to_string()),
        from_address: "mailer@example.com".to_string(),
        sender_identity: None,
    });
    let smtp_channel = db
        .create_channel(&NewChannel {
            name: "Batch SMTP".to_string(),
            kind: ChannelKind::Smtp,
            credential_group_key: smtp_cfg.credential_group_key(),
            encrypted_config: key.encrypt_json(&smtp_cfg).expect("encrypt smtp"),
            capabilities_json: "{}".to_string(),
            min_interval_secs: 5,
            jitter_max_secs: 0,
            hourly_quota: None,
            daily_quota: None,
            use_proxy: false,
            enabled: true,
        })
        .await
        .expect("create smtp channel");

    let enc_dest = key
        .encrypt_json(&DestinationConfig::Smtp(SmtpDestinationConfig {
            to_addresses: vec!["a@example.com".to_string()],
            reply_to: None,
        }))
        .expect("encrypt dest");
    let dest_multi = db
        .create_destination(&NewDestination {
            channel_id: smtp_channel.id,
            name: "Multi Status Dest".to_string(),
            encrypted_config: enc_dest.clone(),
            enabled: true,
        })
        .await
        .expect("dest_multi");
    let dest_chunk2 = db
        .create_destination(&NewDestination {
            channel_id: smtp_channel.id,
            name: "Chunk 2 Dest".to_string(),
            encrypted_config: enc_dest.clone(),
            enabled: true,
        })
        .await
        .expect("dest_chunk2");
    let dest_empty = db
        .create_destination(&NewDestination {
            channel_id: smtp_channel.id,
            name: "Empty Dest".to_string(),
            encrypted_config: enc_dest,
            enabled: true,
        })
        .await
        .expect("dest_empty");

    // Populate all 5 statuses on dest_multi: 2 verified, 1 pending, 1 unverified, 1 unsubscribed, 1 bounced.
    let multi_hmacs: Vec<String> = (1..=6)
        .map(|i| key.smtp_recipient_hmac(&format!("user{i}@example.com")))
        .collect();
    let multi_rows = db
        .sync_smtp_recipients_for_destination(
            dest_multi.id,
            &multi_hmacs,
            SmtpRecipientStatus::Unverified,
            None,
        )
        .await
        .expect("sync multi recipients");
    assert_eq!(multi_rows.len(), 6);
    db.mark_smtp_recipient_verified(multi_rows[0].id, "email_code", 1_700_000_001)
        .await
        .expect("verify 0");
    db.mark_smtp_recipient_verified(multi_rows[1].id, "email_code", 1_700_000_002)
        .await
        .expect("verify 1");
    db.set_smtp_recipient_verification_code(
        multi_rows[2].id,
        &sample_fingerprint("code-2"),
        1_700_001_800,
        1_700_000_003,
    )
    .await
    .expect("pending 2");
    // multi_rows[3] remains unverified
    db.mark_smtp_recipient_unsubscribed(multi_rows[4].id, "one_click", 1_700_000_004)
        .await
        .expect("unsub 4");
    db.mark_smtp_recipient_bounced(multi_rows[5].id, "550 5.1.1 user unknown", 1_700_000_005)
        .await
        .expect("bounce 5");

    // Populate chunk 2 destination with 2 verified recipients.
    let chunk2_hmacs = vec![
        key.smtp_recipient_hmac("chunk2-a@example.com"),
        key.smtp_recipient_hmac("chunk2-b@example.com"),
    ];
    db.sync_smtp_recipients_for_destination(
        dest_chunk2.id,
        &chunk2_hmacs,
        SmtpRecipientStatus::Verified,
        Some("manual"),
    )
    .await
    .expect("sync chunk2 recipients");

    let mut smtp_query_ids: Vec<i64> = vec![dest_multi.id, dest_empty.id, 888_001];
    smtp_query_ids.extend(20_000..20_520);
    smtp_query_ids.push(dest_chunk2.id);
    smtp_query_ids.push(dest_multi.id); // duplicate across chunk boundary must NOT double-count
    assert!(smtp_query_ids.len() > 500);

    let summaries = db
        .get_smtp_recipient_summaries(&smtp_query_ids)
        .await
        .expect("batch smtp summaries");
    let expected_multi = db
        .get_smtp_recipient_summary(dest_multi.id)
        .await
        .expect("single summary multi");
    assert_eq!(
        expected_multi,
        SmtpRecipientSummary {
            total: 6,
            verified: 2,
            pending: 1,
            unverified: 1,
            unsubscribed: 1,
            bounced: 1,
        }
    );
    assert_eq!(summaries.get(&dest_multi.id), Some(&expected_multi));
    assert_eq!(
        summaries.get(&dest_chunk2.id),
        Some(&SmtpRecipientSummary {
            total: 2,
            verified: 2,
            pending: 0,
            unverified: 0,
            unsubscribed: 0,
            bounced: 0,
        })
    );
    assert_eq!(summaries.get(&dest_empty.id), None);
    assert_eq!(summaries.get(&888_001), None);
    assert_eq!(summaries.len(), 2);

    db.close().await;
}
