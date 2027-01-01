//! Isolated SQLite query-count regression test for WebUI list endpoints.
//!
//! Runs in its own integration test binary so a process-wide `tracing` layer observing
//! `sqlx::query` events (including from `sqlx-sqlite` worker threads) has zero noise from
//! concurrent tests.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, COOKIE, HOST, SET_COOKIE};
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use feedcourier::api::{AppState, build_api_router};
use feedcourier::channels::{
    ChannelConfig, ChannelKind, DestinationConfig, PluginChannelConfig, PluginDestinationConfig,
    SmtpChannelConfig, SmtpDestinationConfig, SmtpSecurity,
};
use feedcourier::config::AppConfig;
use feedcourier::crypto::{MasterKey, sha256_hex};
use feedcourier::db::Database;
use feedcourier::db::models::{NewChannel, NewDestination, SmtpRecipientStatus, now_unix};
use feedcourier::scheduler::DeliveryDispatcher;

static SQLX_QUERY_COUNT: AtomicUsize = AtomicUsize::new(0);

struct SqlxQueryCountLayer;

#[derive(Default)]
struct SqlxSummaryVisitor {
    is_pragma: bool,
}

impl tracing::field::Visit for SqlxSummaryVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "summary" && value.trim_start().starts_with("PRAGMA ") {
            self.is_pragma = true;
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "summary" {
            let rendered = format!("{value:?}");
            let trimmed = rendered.trim_matches('"').trim_start();
            if trimmed.starts_with("PRAGMA ") {
                self.is_pragma = true;
            }
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SqlxQueryCountLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() == "sqlx::query" {
            let mut visitor = SqlxSummaryVisitor::default();
            event.record(&mut visitor);
            // Ignore lazy SQLite pool connection-initialization PRAGMA statements so the count
            // strictly measures application queries executed by each HTTP handler.
            if !visitor.is_pragma {
                SQLX_QUERY_COUNT.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

async fn send_json(
    router: &Router,
    method: Method,
    uri: &str,
    cookie: Option<&str>,
    json_body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, bytes::Bytes) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(HOST, "localhost:8080");
    if let Some(c) = cookie {
        builder = builder.header(COOKIE, c);
    }
    let body = if let Some(payload) = json_body {
        builder = builder.header(CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&payload).unwrap())
    } else {
        Body::empty()
    };
    let req = builder.body(body).unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, bytes)
}

async fn measure_get_queries(router: &Router, uri: &str, cookie: &str) -> usize {
    SQLX_QUERY_COUNT.store(0, Ordering::SeqCst);
    let (status, _, _) = send_json(router, Method::GET, uri, Some(cookie), None).await;
    assert_eq!(status, StatusCode::OK, "GET {uri} failed");
    SQLX_QUERY_COUNT.load(Ordering::SeqCst)
}

#[tokio::test]
async fn webui_list_endpoints_maintain_constant_sqlite_query_counts() {
    tracing_subscriber::registry()
        .with(SqlxQueryCountLayer)
        .init();

    let temp_dir = TempDir::new().expect("tempdir");
    let config = AppConfig::with_data_dir(temp_dir.path());
    let db = Database::from_config(&config).await.expect("db");
    let master_key = MasterKey::from_config(&config).expect("master key");
    let dispatcher =
        DeliveryDispatcher::from_db_settings(config.clone(), db.clone(), master_key.clone())
            .await
            .expect("dispatcher")
            .with_smtp_per_recipient_delay(Duration::from_millis(1));
    let router = build_api_router(AppState::new(dispatcher));

    let (st, headers, _) = send_json(
        &router,
        Method::POST,
        "/api/v1/auth/setup",
        None,
        Some(json!({ "password": "correct-horse-battery-query-count" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let cookie = headers
        .get(SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .trim()
        .to_string();

    let now = now_unix();
    db.ensure_plugin_row("link-rewrite", "1.0.0")
        .await
        .expect("ensure link-rewrite");

    // Seed an unloaded JS channel plugin to also verify O(1) fallback queries.
    let unloaded_manifest = json!({
        "id": "unloaded_webhook_channel",
        "name": "Unloaded Webhook",
        "version": "1.0.0",
        "api_version": "1",
        "kind": "channel",
        "runtime": "js",
        "account_schema": {
            "type": "object",
            "properties": { "api_token": { "type": "string", "secret": true } }
        },
        "destination_schema": {
            "type": "object",
            "properties": { "webhook_secret": { "type": "string", "secret": true } }
        }
    });
    db.upsert_js_plugin(
        "unloaded_webhook_channel",
        "custom",
        "channel",
        "1.0.0",
        "// unloaded",
        &sha256_hex(b"// unloaded"),
        &unloaded_manifest.to_string(),
        Some(false),
    )
    .await
    .expect("upsert unloaded plugin");

    let smtp_cfg = ChannelConfig::Smtp(SmtpChannelConfig {
        host: "smtp.example.test".to_string(),
        port: 587,
        security: SmtpSecurity::StartTls,
        username: Some("bot@example.test".to_string()),
        password: Some("smtp-secret".to_string()),
        from_address: "bot@example.test".to_string(),
        sender_identity: None,
    });
    let smtp_channel = db
        .create_channel(&NewChannel {
            name: "SMTP Account".to_string(),
            kind: ChannelKind::Smtp,
            credential_group_key: smtp_cfg.credential_group_key(),
            encrypted_config: master_key.encrypt_json(&smtp_cfg).expect("encrypt smtp"),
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

    let plugin_cfg = ChannelConfig::Plugin(PluginChannelConfig {
        plugin_id: "unloaded_webhook_channel".to_string(),
        config: json!({ "api_token": "secret-account-token" }),
    });
    let plugin_channel = db
        .create_channel(&NewChannel {
            name: "Plugin Account".to_string(),
            kind: ChannelKind::Plugin,
            credential_group_key: plugin_cfg.credential_group_key(),
            encrypted_config: master_key
                .encrypt_json(&plugin_cfg)
                .expect("encrypt plugin channel"),
            capabilities_json: "{}".to_string(),
            min_interval_secs: 5,
            jitter_max_secs: 0,
            hourly_quota: None,
            daily_quota: None,
            use_proxy: false,
            enabled: true,
        })
        .await
        .expect("create plugin channel");

    let seed_batch = |start: usize, count: usize| {
        let db = db.clone();
        let master_key = master_key.clone();
        let smtp_channel_id = smtp_channel.id;
        let plugin_channel_id = plugin_channel.id;
        async move {
            for i in start..(start + count) {
                // Plugin instance + link cache entries
                let inst_cfg = json!({
                    "api_url": format!("https://sho.rt/api-{i}.php"),
                    "auth_mode": "signature",
                    "signature": format!("sig-{i}"),
                    "use_proxy": false
                });
                let inst = db
                    .create_plugin_instance(
                        "link-rewrite",
                        &format!("YOURLS #{i:02}"),
                        &master_key.encrypt_json(&inst_cfg).unwrap(),
                        true,
                    )
                    .await
                    .unwrap();
                db.put_plugin_link_cache_batch(
                    inst.id,
                    &[(
                        sha256_hex(format!("url-{i}").as_bytes()),
                        format!("https://sho.rt/{i}"),
                    )],
                    now,
                )
                .await
                .unwrap();

                // SMTP destination + recipient
                let smtp_dest_cfg = DestinationConfig::Smtp(SmtpDestinationConfig {
                    to_addresses: vec![format!("r{i}@example.test")],
                    reply_to: None,
                });
                let smtp_dest = db
                    .create_destination(&NewDestination {
                        channel_id: smtp_channel_id,
                        name: format!("SMTP Dest #{i:02}"),
                        encrypted_config: master_key.encrypt_json(&smtp_dest_cfg).unwrap(),
                        enabled: true,
                    })
                    .await
                    .unwrap();
                db.sync_smtp_recipients_for_destination(
                    smtp_dest.id,
                    &[master_key.smtp_recipient_hmac(&format!("r{i}@example.test"))],
                    SmtpRecipientStatus::Verified,
                    Some("manual"),
                )
                .await
                .unwrap();

                // Plugin destination
                let plugin_dest_cfg = DestinationConfig::Plugin(PluginDestinationConfig {
                    config: json!({ "webhook_secret": format!("secret-{i}") }),
                });
                db.create_destination(&NewDestination {
                    channel_id: plugin_channel_id,
                    name: format!("Plugin Dest #{i:02}"),
                    encrypted_config: master_key.encrypt_json(&plugin_dest_cfg).unwrap(),
                    enabled: true,
                })
                .await
                .unwrap();
            }
        }
    };

    // Phase 1: Small fixture (2 instances, 2 SMTP dests, 2 plugin dests).
    seed_batch(0, 2).await;

    let smtp_dests_uri = format!("/api/v1/channels/{}/destinations", smtp_channel.id);
    let plugin_dests_uri = format!("/api/v1/channels/{}/destinations", plugin_channel.id);

    let q_plugins_small = measure_get_queries(&router, "/api/v1/plugins", &cookie).await;
    let q_insts_small =
        measure_get_queries(&router, "/api/v1/plugins/link-rewrite/instances", &cookie).await;
    let q_channels_small = measure_get_queries(&router, "/api/v1/channels", &cookie).await;
    let q_smtp_dests_small = measure_get_queries(&router, &smtp_dests_uri, &cookie).await;
    let q_plugin_dests_small = measure_get_queries(&router, &plugin_dests_uri, &cookie).await;

    assert!(q_plugins_small > 0, "expected real SQLite queries counted");
    assert!(q_insts_small > 0, "expected real SQLite queries counted");
    assert!(q_channels_small > 0, "expected real SQLite queries counted");
    assert!(
        q_smtp_dests_small > 0,
        "expected real SQLite queries counted"
    );
    assert!(
        q_plugin_dests_small > 0,
        "expected real SQLite queries counted"
    );

    // Phase 2: Scale up by +10 items per collection (12 total each).
    seed_batch(2, 10).await;

    let q_plugins_large = measure_get_queries(&router, "/api/v1/plugins", &cookie).await;
    let q_insts_large =
        measure_get_queries(&router, "/api/v1/plugins/link-rewrite/instances", &cookie).await;
    let q_channels_large = measure_get_queries(&router, "/api/v1/channels", &cookie).await;
    let q_smtp_dests_large = measure_get_queries(&router, &smtp_dests_uri, &cookie).await;
    let q_plugin_dests_large = measure_get_queries(&router, &plugin_dests_uri, &cookie).await;

    eprintln!(
        "SQLite query counts (small -> large): plugins={q_plugins_small}->{q_plugins_large}, \
         instances={q_insts_small}->{q_insts_large}, channels={q_channels_small}->{q_channels_large}, \
         smtp_dests={q_smtp_dests_small}->{q_smtp_dests_large}, \
         plugin_dests={q_plugin_dests_small}->{q_plugin_dests_large}"
    );

    assert_eq!(
        q_plugins_large, q_plugins_small,
        "GET /api/v1/plugins query count must remain constant"
    );
    assert_eq!(
        q_insts_large, q_insts_small,
        "GET /api/v1/plugins/{{id}}/instances query count must remain constant"
    );
    assert_eq!(
        q_channels_large, q_channels_small,
        "GET /api/v1/channels query count must remain constant"
    );
    assert_eq!(
        q_smtp_dests_large, q_smtp_dests_small,
        "GET /api/v1/channels/{{id}}/destinations (SMTP) query count must remain constant"
    );
    assert_eq!(
        q_plugin_dests_large, q_plugin_dests_small,
        "GET /api/v1/channels/{{id}}/destinations (Plugin) query count must remain constant"
    );
}
