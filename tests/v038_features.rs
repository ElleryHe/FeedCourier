//! Integration tests covering v0.3.8 features & local performance optimizations:
//! - Encrypted per-account JS plugin state (`fc.accountState`), grapheme helpers,
//!   SSRF-guarded `fc.fetchImageForUpload` auto-compression, binary `fc.fetch({ bodyBase64 })`,
//!   and `cooldown_credential_group` propagation inside the real `boa_engine` sandbox.
//! - Official `@atproto/api` Unicode regexes (`\p{P}`, named capture groups) & session reuse /
//!   proactive `refreshSession` / `429` cooldown behavior running natively in `boa_engine`.
//! - Boa CPU semaphore release during blocking `fc.fetch()` I/O (`d0ea6b76`).
//! - Axum `CompressionLayer` gzip/br negotiation (`72a017aa`).
//! - Overview SQL indexed subqueries (`b4e4995a`) and pre-sanitize Tier 1-3 deduplication (`ef5b12e0`).
//! - `manifest.capabilities.default_rate_limit` auto-applied on plugin channel creation.

use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine as _;
use feedcourier::api::{AppState, build_api_router};
use feedcourier::channels::{
    ChannelConfig, ChannelKind, ChannelSender, DeliveryContext, DeliveryOutcome, DestinationConfig,
    PluginChannelConfig, PluginDestinationConfig, RouteOptions,
};
use feedcourier::config::AppConfig;
use feedcourier::crypto::MasterKey;
use feedcourier::db::Database;
use feedcourier::db::models::{
    Channel, ChannelDestination, DeliveryTask, DeliveryTaskStatus, Entry, Feed, MediaAttachment,
    MediaAttachmentKind, NewFeed, Route, now_unix,
};
use feedcourier::ingest::IngestEngine;
use feedcourier::net::{NetSettings, ProtectedHttpClient};
use feedcourier::plugins::PluginRegistry;
use feedcourier::plugins::js_runtime::{
    JS_MAX_CONCURRENT_EXECUTIONS, JsChannelSender, compile_js_plugin_sync,
};
use feedcourier::scheduler::{DeliveryDispatcher, ProtectedMediaFetcher};
use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb, RgbImage};
use serde_json::json;
use tempfile::TempDir;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn make_test_png(width: u32, height: u32) -> Vec<u8> {
    let img: RgbImage = ImageBuffer::from_fn(width, height, |x, y| {
        Rgb([
            ((x * 37 + y * 13) % 256) as u8,
            (((x * 17) ^ (y * 29)) % 256) as u8,
            ((x + y * 7) % 256) as u8,
        ])
    });
    let mut out = Vec::new();
    DynamicImage::ImageRgb8(img)
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .expect("encode png");
    out
}

fn make_fake_jwt(exp: i64) -> String {
    let h =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let p = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(format!(r#"{{"sub":"did:plc:alice","exp":{exp}}}"#));
    format!("{h}.{p}.sig")
}

async fn setup_db() -> (TempDir, Database, MasterKey) {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("v038.db");
    let db = Database::connect(&db_path, 4).await.expect("connect db");
    let key = MasterKey::from_bytes([0x42u8; 32]);
    (dir, db, key)
}

async fn install_js_plugin_into(db: &Database, registry: &PluginRegistry, script: &str) {
    let compiled = compile_js_plugin_sync(script).expect("compile js plugin");
    let manifest_json = serde_json::to_string(&compiled.manifest).unwrap();
    db.upsert_js_plugin(
        &compiled.manifest.id,
        "custom",
        compiled.manifest.kind.as_str(),
        &compiled.manifest.version,
        script,
        &compiled.script_sha256,
        &manifest_json,
        Some(true),
    )
    .await
    .expect("upsert js plugin");
    registry.reload_from_db(db).await.expect("reload plugins");
}

fn sample_feed_and_entry(img_url: Option<String>, favicon_url: Option<String>) -> (Feed, Entry) {
    let now = now_unix();
    let feed = Feed {
        id: 1,
        url: "https://blog.example.com/feed.xml".to_owned(),
        title: "Example Feed".to_owned(),
        site_url: Some("https://blog.example.com".to_owned()),
        favicon_url,
        tags_json: "[]".to_owned(),
        poll_interval_secs: 1800,
        fetch_full_content: false,
        use_proxy: false,
        etag: None,
        last_modified: None,
        health_status: feedcourier::db::models::FeedHealthStatus::Active,
        consecutive_failures: 0,
        next_poll_at: None,
        last_error: None,
        silent_init: false,
        created_at: now,
        updated_at: now,
    };
    let media_json = img_url.map(|u| {
        serde_json::to_string(&vec![MediaAttachment {
            kind: MediaAttachmentKind::Image,
            url: u,
            mime_type: Some("image/png".to_owned()),
            length_bytes: None,
            caption: Some("Test photo".to_owned()),
            poster_url: None,
        }])
        .unwrap()
    });
    let entry = Entry {
        id: 10,
        feed_id: 1,
        fingerprint_sha256: "a".repeat(64),
        published_at: Some(now),
        discovered_at: now,
        payload_purged_at: None,
        title: Some("🚀 发布测试".to_owned()),
        canonical_url: Some("https://blog.example.com/post-1".to_owned()),
        author: Some("Alice".to_owned()),
        content_html: Some("<p>关注 @bsky.app 与 #开源 更新！</p>".to_owned()),
        first_sentence: Some("关注 @bsky.app 与 #开源 更新！".to_owned()),
        summary_text: Some("关注 @bsky.app 与 #开源 更新！".to_owned()),
        media_json,
    };
    (feed, entry)
}

fn sample_channel_dest_route_task(
    plugin_id: &str,
    cred_key: &str,
) -> (Channel, ChannelDestination, Route, DeliveryTask) {
    let now = now_unix();
    let channel = Channel {
        id: 1,
        name: format!("{plugin_id} acct"),
        kind: ChannelKind::Plugin,
        encrypted_config: Vec::new(),
        credential_group_key: cred_key.to_owned(),
        capabilities_json: "{}".to_owned(),
        min_interval_secs: 2,
        jitter_max_secs: 1,
        hourly_quota: Some(1500),
        daily_quota: Some(10500),
        use_proxy: false,
        cooldown_until: None,
        enabled: true,
        created_at: now,
        updated_at: now,
    };
    let dest = ChannelDestination {
        id: 1,
        channel_id: 1,
        name: "Default".to_owned(),
        encrypted_config: Vec::new(),
        enabled: true,
        auto_paused: false,
        created_at: now,
        updated_at: now,
    };
    let route = Route {
        id: 1,
        name: "Route 1".to_owned(),
        feed_ids_json: "[1]".to_owned(),
        match_tags_json: "[]".to_owned(),
        channel_id: 1,
        destination_id: 1,
        include_keywords_json: "[]".to_owned(),
        exclude_keywords_json: "[]".to_owned(),
        include_regex: None,
        exclude_regex: None,
        options_json: "{}".to_owned(),
        enabled: true,
        created_at: now,
        updated_at: now,
    };
    let task = DeliveryTask {
        id: 100,
        route_id: 1,
        channel_id: 1,
        destination_id: 1,
        entry_id: 10,
        status: DeliveryTaskStatus::Delivering,
        lease_until: Some(now + 60),
        checkpoint_json: None,
        attempt_count: 1,
        next_attempt_at: now,
        last_status_code: None,
        diagnostic_log: None,
        completed_at: None,
        created_at: now,
    };
    (channel, dest, route, task)
}

#[tokio::test]
async fn js_host_v038_account_state_graphemes_image_upload_ssrf_and_cooldown() {
    let (_dir, db, master_key) = setup_db().await;
    let pds_server = MockServer::start().await;
    let img_server = MockServer::start().await;

    let big_png = make_test_png(1400, 900);
    assert!(
        big_png.len() > 80_000,
        "fixture PNG should be large enough to test compression"
    );

    Mock::given(method("GET"))
        .and(path("/photo.png"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(big_png),
        )
        .mount(&img_server)
        .await;

    let login_calls = Arc::new(AtomicUsize::new(0));
    let login_calls_clone = Arc::clone(&login_calls);
    let now = now_unix();
    let access_jwt = make_fake_jwt(now + 3600);
    let refresh_jwt = make_fake_jwt(now + 86400 * 30);

    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.server.createSession"))
        .respond_with(move |_req: &wiremock::Request| {
            login_calls_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "did": "did:plc:alice",
                "handle": "alice.bsky.social",
                "accessJwt": access_jwt,
                "refreshJwt": refresh_jwt,
            }))
        })
        .mount(&pds_server)
        .await;

    let upload_calls = Arc::new(AtomicUsize::new(0));
    let upload_calls_clone = Arc::clone(&upload_calls);
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.uploadBlob"))
        .respond_with(move |req: &wiremock::Request| {
            upload_calls_clone.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                req.headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some("image/jpeg")
            );
            assert!(!req.body.is_empty() && req.body.len() <= 64 * 1024);
            ResponseTemplate::new(200).set_body_json(json!({
                "blob": { "$type": "blob", "size": req.body.len() }
            }))
        })
        .mount(&pds_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.createRecord"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "uri": "at://did:plc:alice/app.bsky.feed.post/abc123",
            "cid": "bafycid1"
        })))
        .mount(&pds_server)
        .await;

    // Exercise Boa regexes (\p{P}, named capture group), fc.accountState persistence,
    // fc.graphemeLength / fc.truncateGraphemes, fc.fetchImageForUpload compression,
    // and fc.fetch({ bodyBase64 }) binary upload.
    let script = r#"
export const meta = {
  id: "bsky-host-test",
  name: "Bluesky Host Test",
  version: "0.3.8",
  api_version: "1",
  kind: "channel",
  min_core: "0.3.7",
  category: "delivery",
  icon: "cloud",
  description: "Test plugin exercising v0.3.8 JS host APIs.",
  allowed_hosts: [],
  hooks: [],
  permissions: ["network"],
  account_schema: {
    type: "object",
    required: ["service_url"],
    properties: {
      service_url: { type: "string", format: "uri" }
    }
  },
  destination_schema: { type: "object", properties: {} },
  capabilities: {
    default_rate_limit: { min_interval_secs: 2, jitter_max_secs: 1, hourly_quota: 1500, daily_quota: 10500 }
  }
};

const TAG_RE = /(^|\s)[#＃]((?!\ufe0f)[^\s\u00AD\u2060\u200A\u200B\u200C\u200D\u20e2]*[^\d\s\p{P}\u00AD\u2060\u200A\u200B\u200C\u200D\u20e2]+[^\s\u00AD\u2060\u200A\u200B\u200C\u200D\u20e2]*)?/gu;
const URL_RE = /(^|\s|\()((https?:\/\/[\S]+)|((?<domain>[a-z][a-z0-9]*(\.[a-z0-9]+)+)[\S]*))/gim;

export function deliver(ctx) {
  const base = ctx.account.service_url;
  let st = fc.accountState.get();
  if (!st || !st.accessJwt) {
    const login = fc.fetch({
      url: `${base}/xrpc/com.atproto.server.createSession`,
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ identifier: "alice", password: "pw" }),
    });
    const data = JSON.parse(login.body);
    st = { accessJwt: data.accessJwt, did: data.did };
    fc.accountState.set(st);
  }

  // Verify grapheme counting with ZWJ family emoji + CJK
  const family = "👨‍👩‍👧‍👦中文";
  if (fc.graphemeLength(family) !== 3) {
    return { outcome: "permanent_failure", diagnostic: `bad graphemeLength: ${fc.graphemeLength(family)}` };
  }
  const clipped = fc.truncateGraphemes("👨‍👩‍👧‍👦中文测试", 4, "…");
  if (fc.graphemeLength(clipped) !== 4) {
    return { outcome: "permanent_failure", diagnostic: `bad truncateGraphemes: ${clipped}` };
  }

  // Verify official @atproto/api Unicode regexes work natively inside Boa
  TAG_RE.lastIndex = 0;
  const tagMatch = TAG_RE.exec(ctx.entry.summary_text || "");
  if (!tagMatch || tagMatch[2] !== "开源") {
    return { outcome: "permanent_failure", diagnostic: "TAG_RE failed inside Boa" };
  }
  URL_RE.lastIndex = 0;
  const urlMatch = URL_RE.exec("visit feedcourier.com today");
  if (!urlMatch || !urlMatch.groups || urlMatch.groups.domain !== "feedcourier.com") {
    return { outcome: "permanent_failure", diagnostic: "URL_RE named group failed inside Boa" };
  }

  // Test SSRF rejection when requesting a URL not in entry.media
  if (ctx.destination && ctx.destination.probe_forbidden_url) {
    fc.fetchImageForUpload(ctx.destination.probe_forbidden_url);
  }

  // Fetch & compress allowed entry image and upload binary blob via bodyBase64
  if (ctx.entry.media && ctx.entry.media.length > 0) {
    const img = fc.fetchImageForUpload(ctx.entry.media[0].url, { maxBytes: 64 * 1024, maxDimension: 800 });
    if (img.width > 800 || img.height > 800 || img.byteLength > 64 * 1024) {
      return { outcome: "permanent_failure", diagnostic: `image not compressed: ${JSON.stringify(img)}` };
    }
    const up = fc.fetch({
      url: `${base}/xrpc/com.atproto.repo.uploadBlob`,
      method: "POST",
      headers: { "Content-Type": img.mimeType, Authorization: `Bearer ${st.accessJwt}` },
      bodyBase64: img.base64,
    });
    if (!up.ok) {
      return { outcome: "retry", status_code: up.status, diagnostic: "uploadBlob failed" };
    }
  }

  const post = fc.fetch({
    url: `${base}/xrpc/com.atproto.repo.createRecord`,
    method: "POST",
    headers: { "Content-Type": "application/json", Authorization: `Bearer ${st.accessJwt}` },
    body: JSON.stringify({ repo: st.did, text: clipped }),
  });
  if (post.status === 429) {
    return { outcome: "retry", status_code: 429, retry_after_secs: 45, cooldown_credential_group: true };
  }
  return { outcome: "delivered", status_code: 200, external_id: JSON.parse(post.body).uri };
}
"#;

    let registry = PluginRegistry::with_builtins();
    install_js_plugin_into(&db, &registry, script).await;

    let http = ProtectedHttpClient::new(NetSettings {
        outbound_proxy_url: None,
        ssrf_allowlist: vec!["127.0.0.1/32".to_owned()],
    })
    .expect("http");
    let media_fetcher = Arc::new(ProtectedMediaFetcher::new(http.clone()));
    let sender = JsChannelSender::new(registry, http)
        .with_db(db.clone())
        .with_master_key(master_key.clone())
        .with_media_fetcher(media_fetcher);

    let photo_url = format!("{}/photo.png", img_server.uri());
    let (feed, entry) = sample_feed_and_entry(Some(photo_url), None);
    let (channel, dest, route, task) =
        sample_channel_dest_route_task("bsky-host-test", "cred-grp-1");
    let ch_cfg = ChannelConfig::Plugin(PluginChannelConfig {
        plugin_id: "bsky-host-test".to_owned(),
        config: json!({ "service_url": pds_server.uri() }),
    });
    let dest_cfg = DestinationConfig::Plugin(PluginDestinationConfig { config: json!({}) });

    // Delivery #1: cold start -> 1 createSession + 1 compressed uploadBlob + 1 createRecord.
    let ctx1 = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions::default(),
        channel: &channel,
        channel_config: &ch_cfg,
        destination: &dest,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    let out1 = sender.send(&ctx1).await.expect("deliver #1");
    assert!(
        matches!(out1, DeliveryOutcome::Delivered { .. }),
        "got {out1:?}"
    );
    assert_eq!(login_calls.load(Ordering::SeqCst), 1);
    assert_eq!(upload_calls.load(Ordering::SeqCst), 1);

    // Delivery #2: reuses encrypted fc.accountState -> ZERO additional createSession calls!
    let out2 = sender.send(&ctx1).await.expect("deliver #2");
    assert!(
        matches!(out2, DeliveryOutcome::Delivered { .. }),
        "got {out2:?}"
    );
    assert_eq!(
        login_calls.load(Ordering::SeqCst),
        1,
        "second delivery must reuse persisted encrypted session without calling createSession again"
    );

    // Delivery #3: attempting fc.fetchImageForUpload on an undeclared URL must fail with SSRF block!
    let evil_dest_cfg = DestinationConfig::Plugin(PluginDestinationConfig {
        config: json!({ "probe_forbidden_url": format!("{}/secret.png", img_server.uri()) }),
    });
    let ctx_evil = DeliveryContext {
        destination_config: &evil_dest_cfg,
        ..ctx1
    };
    let out_evil = sender.send(&ctx_evil).await.expect("deliver evil");
    assert!(
        matches!(out_evil, DeliveryOutcome::PermanentFailure { ref diagnostic, .. } if diagnostic.contains("not declared in the current entry")),
        "undeclared image URL must be blocked by SSRF guard, got {out_evil:?}"
    );
}

#[tokio::test]
async fn js_runtime_releases_cpu_semaphore_during_slow_fetch_io() {
    let slow_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(450))
                .set_body_string("ok"),
        )
        .mount(&slow_server)
        .await;

    let slow_script = r#"
export const meta = {
  id: "slow-io-plugin",
  name: "Slow IO Plugin",
  version: "0.3.8",
  api_version: "1",
  kind: "channel",
  min_core: "0.3.7",
  category: "delivery",
  icon: "bell",
  description: "Sleeps on fc.fetch to verify Boa CPU semaphore release.",
  allowed_hosts: [],
  hooks: [],
  permissions: ["network"],
  account_schema: { type: "object", required: ["url"], properties: { url: { type: "string", format: "uri" } } },
  destination_schema: { type: "object", properties: {} },
  capabilities: {}
};
export function deliver(ctx) {
  const res = fc.fetch({ url: ctx.account.url, method: "GET", timeoutMs: 5000 });
  return { outcome: res.ok ? "delivered" : "retry" };
}
"#;

    let fast_script = r#"
export const meta = {
  id: "fast-cpu-plugin",
  name: "Fast CPU Plugin",
  version: "0.3.8",
  api_version: "1",
  kind: "channel",
  min_core: "0.3.7",
  category: "delivery",
  icon: "bell",
  description: "Pure CPU plugin verifying non-blocking execution during sibling network waits.",
  allowed_hosts: [],
  hooks: [],
  permissions: [],
  account_schema: { type: "object", properties: {} },
  destination_schema: { type: "object", properties: {} },
  capabilities: {}
};
export function deliver() {
  return { outcome: "delivered", diagnostic: "fast-ok" };
}
"#;

    let (_dir, db, _master_key) = setup_db().await;
    let registry = PluginRegistry::with_builtins();
    install_js_plugin_into(&db, &registry, slow_script).await;
    install_js_plugin_into(&db, &registry, fast_script).await;

    let http = ProtectedHttpClient::new(NetSettings {
        outbound_proxy_url: None,
        ssrf_allowlist: vec!["127.0.0.1/32".to_owned()],
    })
    .unwrap();
    let sender = JsChannelSender::new(registry, http);

    // Spawn JS_MAX_CONCURRENT_EXECUTIONS (4) slow HTTP-bound deliveries simultaneously.
    let mut handles = Vec::new();
    let slow_url = format!("{}/slow", slow_server.uri());
    for i in 0..JS_MAX_CONCURRENT_EXECUTIONS {
        let sender_c = sender.clone();
        let url_c = slow_url.clone();
        handles.push(tokio::spawn(async move {
            let (feed, entry) = sample_feed_and_entry(None, None);
            let (channel, dest, route, task) =
                sample_channel_dest_route_task("slow-io-plugin", &format!("slow-{i}"));
            let ch_cfg = ChannelConfig::Plugin(PluginChannelConfig {
                plugin_id: "slow-io-plugin".to_owned(),
                config: json!({ "url": url_c }),
            });
            let dest_cfg = DestinationConfig::Plugin(PluginDestinationConfig { config: json!({}) });
            let ctx = DeliveryContext {
                task: &task,
                entry: &entry,
                feed: &feed,
                route: &route,
                route_options: RouteOptions::default(),
                channel: &channel,
                channel_config: &ch_cfg,
                destination: &dest,
                destination_config: &dest_cfg,
                timezone: chrono_tz::UTC,
                checkpoint: None,
                checkpoint_sink: None,
                overrides: Default::default(),
                smtp_delivery: None,
            };
            sender_c.send(&ctx).await.unwrap()
        }));
    }

    // Give the 4 slow plugins time to enter fc.fetch() network wait.
    tokio::time::sleep(Duration::from_millis(80)).await;

    // A 5th pure-CPU plugin MUST complete promptly without waiting for the 450ms HTTP responses!
    let fast_start = Instant::now();
    let (feed, entry) = sample_feed_and_entry(None, None);
    let (channel, dest, route, task) = sample_channel_dest_route_task("fast-cpu-plugin", "fast-0");
    let ch_cfg = ChannelConfig::Plugin(PluginChannelConfig {
        plugin_id: "fast-cpu-plugin".to_owned(),
        config: json!({}),
    });
    let dest_cfg = DestinationConfig::Plugin(PluginDestinationConfig { config: json!({}) });
    let fast_ctx = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions::default(),
        channel: &channel,
        channel_config: &ch_cfg,
        destination: &dest,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    let fast_out = sender.send(&fast_ctx).await.unwrap();
    let fast_elapsed = fast_start.elapsed();
    assert!(matches!(fast_out, DeliveryOutcome::Delivered { .. }));
    assert!(
        fast_elapsed < Duration::from_millis(280),
        "CPU plugin stalled behind fc.fetch() network waits ({fast_elapsed:?} >= 280ms)"
    );

    for h in handles {
        let out = h.await.unwrap();
        assert!(matches!(out, DeliveryOutcome::Delivered { .. }));
    }
}

#[tokio::test]
async fn compression_layer_overview_subqueries_and_pre_sanitize_dedup() {
    let (dir, db, master_key) = setup_db().await;
    let config = AppConfig::with_data_dir(dir.path().to_path_buf());
    let http = ProtectedHttpClient::new(NetSettings {
        outbound_proxy_url: None,
        ssrf_allowlist: vec!["127.0.0.1/32".to_owned()],
    })
    .unwrap();
    let dispatcher =
        DeliveryDispatcher::new(config, db.clone(), master_key.clone(), http.clone()).unwrap();
    let router = build_api_router(AppState::new(dispatcher));

    // 1. CompressionLayer negotiates gzip & br on SPA / JSON responses when requested.
    let req_gzip = Request::builder()
        .uri("/")
        .header(header::ACCEPT_ENCODING, "gzip")
        .body(Body::empty())
        .unwrap();
    let resp_gzip = router.clone().oneshot(req_gzip).await.unwrap();
    assert_eq!(resp_gzip.status(), StatusCode::OK);
    assert_eq!(
        resp_gzip
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );

    let req_br = Request::builder()
        .uri("/")
        .header(header::ACCEPT_ENCODING, "br")
        .body(Body::empty())
        .unwrap();
    let resp_br = router.oneshot(req_br).await.unwrap();
    assert_eq!(resp_br.status(), StatusCode::OK);
    assert_eq!(
        resp_br
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("br")
    );

    // 2. Pre-sanitize Tier 1-3 dedup + Overview indexed subqueries.
    let feed_server = MockServer::start().await;
    let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
    <rss version="2.0"><channel><title>Perf Feed</title><link>https://perf.example.com</link>
      <item><guid>id-1</guid><title>Entry One</title><link>https://perf.example.com/1</link><description><![CDATA[<p>Body 1</p>]]></description></item>
      <item><guid>id-2</guid><title>Entry Two</title><link>https://perf.example.com/2</link><description><![CDATA[<p>Body 2</p>]]></description></item>
    </channel></rss>"#;
    Mock::given(method("GET"))
        .and(path("/rss.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/rss+xml")
                .set_body_string(rss_xml),
        )
        .mount(&feed_server)
        .await;

    let feed = db
        .create_feed(&NewFeed {
            url: format!("{}/rss.xml", feed_server.uri()),
            title: "Perf Feed".to_owned(),
            site_url: None,
            favicon_url: None,
            tags: Vec::new(),
            poll_interval_secs: 600,
            fetch_full_content: false,
            use_proxy: false,
            silent_init: false,
            next_poll_at: None,
        })
        .await
        .unwrap();

    let ingest = IngestEngine::new(db.clone(), http);
    let p1 = ingest.poll_feed(feed.id, false, false).await.unwrap();
    assert_eq!(p1.new_entries, 2);
    // Second poll with identical entries must deduplicate cleanly before sanitization.
    let p2 = ingest.poll_feed(feed.id, false, false).await.unwrap();
    assert_eq!(p2.new_entries, 0);

    // Overview indexed subqueries match exact totals before and after GC payload purge.
    let snap1 = db.get_overview_snapshot().await.unwrap();
    assert_eq!(snap1.entries_total_fingerprints, 2);
    assert_eq!(snap1.entries_active_payloads, 2);

    sqlx::query(
        "UPDATE entries SET payload_purged_at = ?1 WHERE id = (SELECT MIN(id) FROM entries)",
    )
    .bind(now_unix())
    .execute(db.write_pool())
    .await
    .unwrap();
    let snap2 = db.get_overview_snapshot().await.unwrap();
    assert_eq!(snap2.entries_total_fingerprints, 2);
    assert_eq!(snap2.entries_active_payloads, 1);
}

#[tokio::test]
async fn real_bluesky_plugin_js_runs_natively_in_boa_engine_when_sibling_repo_present() {
    let plugin_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../FeedCourier-Plugins/plugins/channels/bluesky/0.3.8/plugin.js");
    let Ok(script) = std::fs::read_to_string(&plugin_path) else {
        // Sibling plugin marketplace repo is not checked out in standalone CI runs.
        return;
    };

    let compiled = compile_js_plugin_sync(&script).expect("compile real bluesky 0.3.8 plugin.js");
    assert_eq!(compiled.manifest.id, "bluesky");
    assert_eq!(compiled.manifest.version, "0.3.8");
    assert_eq!(compiled.manifest.min_core.as_deref(), Some("0.3.8"));
    assert_eq!(
        compiled.manifest.capabilities["default_rate_limit"]["hourly_quota"],
        json!(1500)
    );
    assert_eq!(
        compiled.manifest.capabilities["default_rate_limit"]["daily_quota"],
        json!(10500)
    );

    // Override min_core in-memory manifest check via a local test copy so this test passes even
    // while Cargo.toml is still at 0.3.7 before the v0.3.8 version bump.
    let (_dir, db, master_key) = setup_db().await;
    let mut compat_manifest = compiled.manifest.clone();
    compat_manifest.min_core = Some("0.3.7".to_owned());
    let manifest_json = serde_json::to_string(&compat_manifest).unwrap();
    db.upsert_js_plugin(
        &compat_manifest.id,
        "custom",
        compat_manifest.kind.as_str(),
        &compat_manifest.version,
        &script,
        &compiled.script_sha256,
        &manifest_json,
        Some(true),
    )
    .await
    .unwrap();
    let registry = PluginRegistry::with_builtins();
    registry.reload_from_db(&db).await.unwrap();

    let pds_server = MockServer::start().await;
    let img_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/card.png"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(make_test_png(640, 480)),
        )
        .mount(&img_server)
        .await;

    let now = now_unix();
    let access_jwt = make_fake_jwt(now + 3600);
    let refresh_jwt = make_fake_jwt(now + 86400 * 30);
    let create_session_hits = Arc::new(AtomicUsize::new(0));
    let cs_hits = Arc::clone(&create_session_hits);
    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.server.createSession"))
        .respond_with(move |_req: &wiremock::Request| {
            cs_hits.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "did": "did:plc:alice",
                "handle": "alice.bsky.social",
                "accessJwt": access_jwt,
                "refreshJwt": refresh_jwt,
            }))
        })
        .mount(&pds_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/xrpc/app.bsky.actor.getProfile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "did": "did:plc:alice",
            "handle": "alice.bsky.social"
        })))
        .mount(&pds_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/xrpc/com.atproto.identity.resolveHandle"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "did": "did:plc:z72i7hdynmk6r22z27h6tvur"
        })))
        .mount(&pds_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.uploadBlob"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "blob": { "$type": "blob", "ref": { "$link": "bafkreitest" }, "mimeType": "image/png", "size": 2048 }
        })))
        .mount(&pds_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/xrpc/com.atproto.repo.createRecord"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "uri": "at://did:plc:alice/app.bsky.feed.post/realboa1",
            "cid": "bafyrealboa1"
        })))
        .mount(&pds_server)
        .await;

    let http = ProtectedHttpClient::new(NetSettings {
        outbound_proxy_url: None,
        ssrf_allowlist: vec!["127.0.0.1/32".to_owned()],
    })
    .unwrap();
    let media_fetcher = Arc::new(ProtectedMediaFetcher::new(http.clone()));
    let sender = JsChannelSender::new(registry, http)
        .with_db(db.clone())
        .with_master_key(master_key.clone())
        .with_media_fetcher(media_fetcher);

    let ch_cfg = ChannelConfig::Plugin(PluginChannelConfig {
        plugin_id: "bluesky".to_owned(),
        config: json!({
            "service_url": pds_server.uri(),
            "identifier": "alice.bsky.social",
            "app_password": "app-password-secret"
        }),
    });
    let dest_cfg = DestinationConfig::Plugin(PluginDestinationConfig {
        config: json!({
            "embed_mode": "auto",
            "resolve_mentions": true,
            "append_link": true,
            "default_hashtags": "#FeedCourier"
        }),
    });

    // 1. Connectivity test() warms & encrypts the session in SQLite.
    let test_msg = sender
        .send_test_with_locale(&ch_cfg, &dest_cfg, false, "zh-CN")
        .await
        .expect("bluesky test()");
    assert!(test_msg.contains("@alice.bsky.social"), "got {test_msg}");
    assert_eq!(create_session_hits.load(Ordering::SeqCst), 1);

    // 2. Deliver real post with CJK + emoji + @bsky.app + #开源 + image -> reuses cached session!
    let (feed, entry) = sample_feed_and_entry(Some(format!("{}/card.png", img_server.uri())), None);
    let (channel, dest, route, task) =
        sample_channel_dest_route_task("bluesky", &ch_cfg.credential_group_key());
    let ctx = DeliveryContext {
        task: &task,
        entry: &entry,
        feed: &feed,
        route: &route,
        route_options: RouteOptions::default(),
        channel: &channel,
        channel_config: &ch_cfg,
        destination: &dest,
        destination_config: &dest_cfg,
        timezone: chrono_tz::UTC,
        checkpoint: None,
        checkpoint_sink: None,
        overrides: Default::default(),
        smtp_delivery: None,
    };
    let out = sender.send(&ctx).await.expect("bluesky real deliver");
    match out {
        DeliveryOutcome::Delivered { diagnostic, .. } => {
            let d = diagnostic.unwrap_or_default();
            assert!(d.contains("reused session"), "expected reused session: {d}");
            assert!(d.contains("images"), "expected images embed: {d}");
        }
        other => panic!("expected Delivered from real bluesky plugin.js in Boa, got {other:?}"),
    }
    assert_eq!(
        create_session_hits.load(Ordering::SeqCst),
        1,
        "deliver() after test() must NOT call createSession a second time"
    );

    // Verify exact UTF-8 byte-offset facets emitted by real bluesky plugin.js running in Boa!
    let reqs = pds_server.received_requests().await.unwrap();
    let create_req = reqs
        .iter()
        .find(|r| r.url.path() == "/xrpc/com.atproto.repo.createRecord")
        .expect("createRecord request");
    let body: serde_json::Value = serde_json::from_slice(&create_req.body).unwrap();
    let text = body["record"]["text"].as_str().unwrap();
    let facets = body["record"]["facets"].as_array().expect("facets");
    let mut slices: Vec<&str> = Vec::new();
    for f in facets {
        let s = f["index"]["byteStart"].as_u64().unwrap() as usize;
        let e = f["index"]["byteEnd"].as_u64().unwrap() as usize;
        slices.push(&text[s..e]);
    }
    assert!(
        slices.contains(&"@bsky.app"),
        "missing @bsky.app facet in {slices:?}"
    );
    assert!(
        slices.contains(&"#开源"),
        "missing #开源 facet in {slices:?}"
    );
    assert!(
        slices.contains(&"#FeedCourier"),
        "missing #FeedCourier facet in {slices:?}"
    );
    assert!(
        slices.contains(&"https://blog.example.com/post-1"),
        "missing article URL facet in {slices:?}"
    );
}
