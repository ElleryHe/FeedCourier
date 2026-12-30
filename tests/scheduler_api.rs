//! End-to-end integration tests for Wave 2b:
//! - Background Scheduler (`DeliveryDispatcher`, `ProtectedMediaFetcher`, lease recovery, quotas,
//!   shared `credential_group_key` cooldowns, pacing + jitter, Notion `202` async deferral, GC)
//! - Full `/api/v1/*` Axum REST server, `fc_session` HttpOnly cookie auth, and `rust-embed` SPA.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE, COOKIE, HOST, SET_COOKIE};
use axum::http::{Method, Request, StatusCode};
use bytes::Bytes;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use feedcourier::api::{AppState, build_api_router};
use feedcourier::channels::notion::NotionSender;
use feedcourier::channels::{
    ChannelConfig, ChannelKind, DeliveryCheckpoint, DestinationConfig, NotionChannelConfig,
    NotionColumnMapping, NotionDestinationConfig, RouteOptions, TelegramChannelConfig,
    TelegramDeliveryMode, TelegramDestinationConfig,
};
use feedcourier::config::AppConfig;
use feedcourier::crypto::{MasterKey, sha256_hex};
use feedcourier::db::Database;
use feedcourier::db::models::{
    DeliveryTaskStatus, MediaAttachment, MediaAttachmentKind, NewChannel, NewDestination, NewEntry,
    NewFeed, NewRoute, UpdateChannel, now_unix,
};
use feedcourier::net::{NetSettings, ProtectedHttpClient};
use feedcourier::scheduler::{DeliveryDispatcher, ProtectedMediaFetcher};

struct TestHarness {
    _temp_dir: TempDir,
    config: AppConfig,
    db: Database,
    master_key: MasterKey,
    dispatcher: DeliveryDispatcher,
    router: Router,
}

impl TestHarness {
    async fn new() -> Self {
        Self::with_builder(|d| d).await
    }

    async fn with_builder<F>(customize: F) -> Self
    where
        F: FnOnce(DeliveryDispatcher) -> DeliveryDispatcher,
    {
        let temp_dir = TempDir::new().expect("tempdir must create");
        let mut config = AppConfig::with_data_dir(temp_dir.path());
        config.retention_hours = 24;

        let db = Database::from_config(&config)
            .await
            .expect("SQLite database must initialize");
        let master_key = MasterKey::from_config(&config).expect("master key must initialize");
        let http = ProtectedHttpClient::with_defaults();

        let dispatcher = customize(
            DeliveryDispatcher::new(config.clone(), db.clone(), master_key.clone(), http)
                .expect("DeliveryDispatcher must build"),
        );
        let state = AppState::new(dispatcher.clone());
        let router = build_api_router(state);

        Self {
            _temp_dir: temp_dir,
            config,
            db,
            master_key,
            dispatcher,
            router,
        }
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        cookie: Option<&str>,
        json_body: Option<Value>,
    ) -> (StatusCode, axum::http::HeaderMap, Bytes) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(HOST, "localhost:8080");

        if let Some(c) = cookie {
            builder = builder.header(COOKIE, c);
        }

        let body = if let Some(payload) = json_body {
            builder = builder.header(CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&payload).expect("JSON request body must serialize"))
        } else {
            Body::empty()
        };

        let req = builder.body(body).expect("HTTP request must build");
        let resp = self
            .router
            .clone()
            .oneshot(req)
            .await
            .expect("Axum oneshot must succeed");

        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("response body must collect")
            .to_bytes();

        (status, headers, bytes)
    }

    async fn setup_admin_and_cookie(&self) -> String {
        let (status, headers, body) = self
            .send(
                Method::POST,
                "/api/v1/auth/setup",
                None,
                Some(json!({ "password": "correct-horse-battery" })),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "setup failed: {}",
            String::from_utf8_lossy(&body)
        );
        extract_session_cookie_pair(&headers)
    }
}

fn extract_session_cookie_pair(headers: &axum::http::HeaderMap) -> String {
    let raw = headers
        .get(SET_COOKIE)
        .expect("Set-Cookie header must be present")
        .to_str()
        .expect("Set-Cookie must be ASCII");
    raw.split(';')
        .next()
        .expect("cookie pair must exist")
        .trim()
        .to_string()
}

fn parse_json(bytes: &Bytes) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|err| {
        panic!(
            "expected valid JSON response ({err}), got: {}",
            String::from_utf8_lossy(bytes)
        )
    })
}

#[tokio::test]
async fn auth_lifecycle_and_session_guard() {
    let h = TestHarness::new().await;

    // 1. Public health check works without authentication.
    let (status, _, body) = h.send(Method::GET, "/api/v1/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let health = parse_json(&body);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["license"], "AGPL-3.0");

    // 2. Fresh instance reports `setup_required: true, authenticated: false`.
    let (status, _, body) = h.send(Method::GET, "/api/v1/auth/status", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let auth_status = parse_json(&body);
    assert_eq!(auth_status["setup_required"], true);
    assert_eq!(auth_status["authenticated"], false);

    // 3. Protected endpoint rejects unauthenticated requests with 401 JSON.
    let (status, _, body) = h.send(Method::GET, "/api/v1/overview", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let err_json = parse_json(&body);
    assert_eq!(err_json["error"], "Authentication required");

    // 4. Short password (< 8 chars) is rejected with 400.
    let (status, _, _) = h
        .send(
            Method::POST,
            "/api/v1/auth/setup",
            None,
            Some(json!({ "password": "short" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 5. Initial setup hashes password via Argon2id and issues HttpOnly `fc_session` cookie.
    let (status, headers, body) = h
        .send(
            Method::POST,
            "/api/v1/auth/setup",
            None,
            Some(json!({ "password": "super-secret-admin-pw" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&body)["ok"], true);

    let set_cookie_raw = headers
        .get(SET_COOKIE)
        .expect("Set-Cookie missing")
        .to_str()
        .unwrap();
    assert!(set_cookie_raw.contains("fc_session="));
    assert!(set_cookie_raw.contains("HttpOnly"));
    assert!(set_cookie_raw.contains("SameSite=Lax"));
    assert!(set_cookie_raw.contains("Max-Age=2592000"));
    let session_cookie = extract_session_cookie_pair(&headers);

    // 6. Calling `/auth/setup` a second time is rejected with 409 Conflict.
    let (status, _, _) = h
        .send(
            Method::POST,
            "/api/v1/auth/setup",
            None,
            Some(json!({ "password": "another-password-123" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // 7. Authenticated `/overview` and `/auth/status` now succeed.
    let (status, _, body) = h
        .send(
            Method::GET,
            "/api/v1/auth/status",
            Some(&session_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let auth_status = parse_json(&body);
    assert_eq!(auth_status["setup_required"], false);
    assert_eq!(auth_status["authenticated"], true);

    let (status, _, body) = h
        .send(Method::GET, "/api/v1/overview", Some(&session_cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let overview = parse_json(&body);
    assert_eq!(overview["feeds"]["active"], 0);
    assert_eq!(overview["tasks"]["queued"], 0);

    // 8. Logout invalidates the DB session and sets `Max-Age=0`.
    let (status, logout_headers, _) = h
        .send(
            Method::POST,
            "/api/v1/auth/logout",
            Some(&session_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let logout_cookie = logout_headers.get(SET_COOKIE).unwrap().to_str().unwrap();
    assert!(logout_cookie.contains("Max-Age=0"));

    // Reusing the logged-out session token returns 401.
    let (status, _, _) = h
        .send(Method::GET, "/api/v1/overview", Some(&session_cookie), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 9. Login rejects bad password with 401, then issues fresh session on valid password.
    let (status, _, _) = h
        .send(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "username": "Courier", "password": "wrong-password-999" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, login_headers, _) = h
        .send(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "username": "Courier", "password": "super-secret-admin-pw" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let new_cookie = extract_session_cookie_pair(&login_headers);

    let (status, _, _) = h
        .send(Method::GET, "/api/v1/overview", Some(&new_cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn static_spa_router_and_api_404_separation() {
    let h = TestHarness::new().await;

    // 1. Root `/` returns embedded `web/dist/index.html`.
    let (status, headers, body) = h.send(Method::GET, "/", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let ct = headers.get(CONTENT_TYPE).unwrap().to_str().unwrap();
    assert!(ct.starts_with("text/html"));
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("<div id=\"root\">"));

    // 2. SPA client-side deep link `/routes` falls back to `index.html`.
    let (status, headers, body) = h.send(Method::GET, "/routes", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let ct = headers.get(CONTENT_TYPE).unwrap().to_str().unwrap();
    assert!(ct.starts_with("text/html"));
    assert_eq!(String::from_utf8_lossy(&body), html);

    // 3. Exact static asset `/favicon.svg` is served with SVG MIME type.
    let (status, headers, _) = h.send(Method::GET, "/favicon.svg", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let svg_ct = headers.get(CONTENT_TYPE).unwrap().to_str().unwrap();
    assert!(svg_ct.contains("image/svg+xml"));

    // 4. Missing hashed asset under `/assets/*` returns 404 (not HTML).
    let (status, _, _) = h
        .send(Method::GET, "/assets/does-not-exist-999.js", None, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 5. Unknown `/api/v1/unknown` returns JSON 404 (even when authenticated).
    let cookie = h.setup_admin_and_cookie().await;
    let (status, headers, body) = h
        .send(Method::GET, "/api/v1/unknown", Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        headers
            .get(CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/json")
    );
    assert_eq!(parse_json(&body)["code"], "not_found");
}

#[tokio::test]
async fn end_to_end_settings_hot_reload_telegram_pipeline_and_secret_masking() {
    let mock_server = MockServer::start().await;
    let h = TestHarness::new().await;
    let cookie = h.setup_admin_and_cookie().await;

    let rss_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0">
          <channel>
            <title>Rust Release Blog</title>
            <link>{base}</link>
            <description>Official Rust announcements</description>
            <item>
              <guid>rust-1-90</guid>
              <title>Announcing Rust 1.90</title>
              <link>{base}/posts/rust-1-90</link>
              <pubDate>Fri, 13 Nov 2026 10:00:00 GMT</pubDate>
              <description><![CDATA[<p>Rust 1.90 brings faster async traits.</p><img src="{base}/media/banner.png"/>]]></description>
            </item>
            <item>
              <guid>rust-1-89</guid>
              <title>Announcing Rust 1.89</title>
              <link>{base}/posts/rust-1-89</link>
              <pubDate>Thu, 12 Nov 2026 10:00:00 GMT</pubDate>
              <description><![CDATA[<p>Previous Rust release notes.</p>]]></description>
            </item>
          </channel>
        </rss>"#,
        base = mock_server.uri()
    );

    Mock::given(method("GET"))
        .and(path("/rss.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/rss+xml")
                .set_body_string(rss_xml),
        )
        .mount(&mock_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/media/banner.png"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4]),
        )
        .mount(&mock_server)
        .await;

    // Mock Telegram Bot API (`getMe` + `sendRichMessage`).
    Mock::given(method("GET"))
        .and(path("/bot123456789:ABCDEF_super_secret_token_WXYZ/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": {
                "id": 123456789_i64,
                "is_bot": true,
                "first_name": "FeedCourierBot",
                "username": "feedcourier_bot"
            }
        })))
        .mount(&mock_server)
        .await;

    Mock::given(method("POST"))
        .and(path(
            "/bot123456789:ABCDEF_super_secret_token_WXYZ/sendRichMessage",
        ))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            if body.get("chat_id").is_none() {
                // Capability probe (`{}`) -> 400 Bad Request ("chat_id is empty") proves method exists!
                ResponseTemplate::new(400).set_body_json(json!({
                    "ok": false,
                    "error_code": 400,
                    "description": "Bad Request: chat_id is empty"
                }))
            } else {
                assert_eq!(body["chat_id"], "-100999888");
                ResponseTemplate::new(200).set_body_json(json!({
                    "ok": true,
                    "result": { "message_id": 777 }
                }))
            }
        })
        .mount(&mock_server)
        .await;

    // 1. Before SSRF allowlisting `127.0.0.1/32`, feed preview to loopback is blocked (`403`).
    let feed_url = format!("{}/rss.xml", mock_server.uri());
    let (status, _, body) = h
        .send(
            Method::POST,
            "/api/v1/feeds/preview",
            Some(&cookie),
            Some(json!({
                "url": feed_url,
                "fetch_full_content": false,
                "use_proxy": false
            })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(parse_json(&body)["code"], "ssrf_blocked");

    // 2. Invalid CIDR in `PUT /api/v1/settings` returns 400 without mutating runtime settings.
    let (status, _, _) = h
        .send(
            Method::PUT,
            "/api/v1/settings",
            Some(&cookie),
            Some(json!({
                "outbound_proxy_url": null,
                "ssrf_allowlist": ["999.999.999.999/99"]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 3. Valid `PUT /api/v1/settings` allowlisting loopback hot-reloads `ProtectedHttpClient` & `ProtectedMediaFetcher`.
    let (status, _, body) = h
        .send(
            Method::PUT,
            "/api/v1/settings",
            Some(&cookie),
            Some(json!({
                "outbound_proxy_url": null,
                "ssrf_allowlist": ["127.0.0.1/32", "::1/128"]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        parse_json(&body)["ssrf_allowlist"],
        json!(["127.0.0.1/32", "::1/128"])
    );

    // 3b. Partial `PUT /api/v1/settings` with `{ "locale": "zh-CN" }` updates system locale
    //     without clobbering `ssrf_allowlist` or `outbound_proxy_url`.
    let (status, _, locale_body) = h
        .send(
            Method::PUT,
            "/api/v1/settings",
            Some(&cookie),
            Some(json!({ "locale": "zh-CN" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let locale_json = parse_json(&locale_body);
    assert_eq!(locale_json["locale"], json!("zh-CN"));
    assert_eq!(
        locale_json["ssrf_allowlist"],
        json!(["127.0.0.1/32", "::1/128"])
    );
    assert_eq!(
        h.dispatcher.locale(),
        feedcourier::db::models::AppLocale::ZhCn
    );

    // Verify `ProtectedMediaFetcher` also shares the hot-reloaded SSRF allowlist immediately.
    use feedcourier::channels::telegram::MediaStreamFetcher as _;
    let media_fetcher: std::sync::Arc<ProtectedMediaFetcher> = h.dispatcher.media_fetcher();
    let fetched_media = media_fetcher
        .fetch_media(
            &format!("{}/media/banner.png", mock_server.uri()),
            1024 * 1024,
            false,
        )
        .await
        .expect("ProtectedMediaFetcher must honor hot-reloaded SSRF allowlist");
    assert_eq!(fetched_media.content_type.as_deref(), Some("image/png"));
    assert_eq!(fetched_media.filename, "banner.png");

    // Live feed preview now succeeds!
    let (status, _, body) = h
        .send(
            Method::POST,
            "/api/v1/feeds/preview",
            Some(&cookie),
            Some(json!({
                "url": feed_url,
                "fetch_full_content": false,
                "use_proxy": false
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let preview = parse_json(&body);
    assert_eq!(preview["feed_title"], "Rust Release Blog");
    assert_eq!(preview["items"].as_array().unwrap().len(), 2);

    // 4. Create Telegram channel account + initial destination, verify secret masking & capability
    //    probing, then PATCH destination `chat_id` and PATCH account without losing `bot_token`.
    let (status, _, body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "name": "TG Releases",
                "kind": "telegram",
                "config": {
                    "kind": "telegram",
                    "bot_token": "123456789:ABCDEF_super_secret_token_WXYZ",
                    "api_base_url": mock_server.uri()
                },
                "initial_destination": {
                    "name": "Primary Group",
                    "config": {
                        "kind": "telegram",
                        "chat_id": "-100111222"
                    },
                    "enabled": true
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "hourly_quota": null,
                "daily_quota": null,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let created_ch = parse_json(&body);
    let channel_id = created_ch["id"].as_i64().unwrap();
    let destination_id = created_ch["destinations"][0]["id"].as_i64().unwrap();
    assert_eq!(created_ch["capabilities"]["supports_rich_message"], true);

    let (status, _, list_body) = h
        .send(Method::GET, "/api/v1/channels", Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let raw_channels_str = String::from_utf8_lossy(&list_body);
    assert!(
        !raw_channels_str.contains("ABCDEF_super_secret_token"),
        "GET /api/v1/channels must NEVER leak raw bot_token"
    );
    let channels_json = parse_json(&list_body);
    assert_eq!(channels_json[0]["config"]["bot_token_hint"], "1234••••WXYZ");
    assert_eq!(
        channels_json[0]["destinations"][0]["config"]["chat_id"],
        "-100111222"
    );

    // PATCH account name omitting `bot_token` -> preserves encrypted `bot_token`!
    let (status, _, patch_acct_body) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/channels/{channel_id}"),
            Some(&cookie),
            Some(json!({
                "name": "TG Releases Account",
                "config": {
                    "kind": "telegram"
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let patched_ch = parse_json(&patch_acct_body);
    assert_eq!(patched_ch["config"]["bot_token_hint"], "1234••••WXYZ");

    // PATCH destination `chat_id` -> updates target cleanly!
    let (status, _, patch_dest_body) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/destinations/{destination_id}"),
            Some(&cookie),
            Some(json!({
                "config": {
                    "kind": "telegram",
                    "chat_id": "-100999888"
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let patched_dest = parse_json(&patch_dest_body);
    assert_eq!(patched_dest["config"]["chat_id"], "-100999888");

    // 5. Invalid regex on `POST /api/v1/routes` returns 400; valid route returns 201.
    let (status, _, _) = h
        .send(
            Method::POST,
            "/api/v1/routes",
            Some(&cookie),
            Some(json!({
                "name": "Bad Regex Route",
                "feed_ids": [],
                "match_tags": ["rust"],
                "destination_id": destination_id,
                "include_keywords": [],
                "exclude_keywords": [],
                "include_regex": "[unclosed-group",
                "exclude_regex": null,
                "options": { "telegram_mode": "rich_message", "link_preview": true },
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, route_body) = h
        .send(
            Method::POST,
            "/api/v1/routes",
            Some(&cookie),
            Some(json!({
                "name": "Rust -> Telegram",
                "feed_ids": [],
                "match_tags": ["rust"],
                "destination_id": destination_id,
                "include_keywords": ["Rust"],
                "exclude_keywords": [],
                "include_regex": null,
                "exclude_regex": null,
                "options": { "telegram_mode": "rich_message", "link_preview": true },
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let route_json = parse_json(&route_body);
    let route_id = route_json["id"].as_i64().unwrap();
    assert_eq!(route_json["destination_id"], destination_id);

    // 6. `POST /api/v1/feeds` with `silent_init: true, push_latest_one: true` fingerprints both
    // items and enqueues exactly 1 task for the newest entry.
    let (status, _, feed_body) = h
        .send(
            Method::POST,
            "/api/v1/feeds",
            Some(&cookie),
            Some(json!({
                "url": feed_url,
                "tags": ["rust"],
                "poll_interval_secs": 900,
                "fetch_full_content": false,
                "use_proxy": false,
                "silent_init": true,
                "push_latest_one": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let created_feed = parse_json(&feed_body);
    let feed_id = created_feed["id"].as_i64().unwrap();
    assert_eq!(created_feed["title"], "Rust Release Blog");
    // `silent_init` automatically clears to `false` once the initial poll succeeds.
    assert_eq!(created_feed["silent_init"], false);

    let snap_before = h.db.get_overview_snapshot().await.unwrap();
    assert_eq!(snap_before.entries_total_fingerprints, 2);
    assert_eq!(snap_before.entries_active_payloads, 1);
    assert_eq!(snap_before.tasks_queued, 1);

    // 7. Run outbox worker tick -> delivers to mock Telegram Bot API (`-100999888`) using preserved secret!
    let processed = h.dispatcher.process_next_outbox_task().await.unwrap();
    assert!(processed);
    assert!(!h.dispatcher.process_next_outbox_task().await.unwrap());

    let (status, _, tasks_body) = h
        .send(
            Method::GET,
            "/api/v1/tasks?status=delivered&limit=10",
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let tasks = parse_json(&tasks_body);
    let tasks_arr = tasks.as_array().unwrap();
    assert_eq!(tasks_arr.len(), 1);
    assert_eq!(tasks_arr[0]["status"], "delivered");
    assert_eq!(tasks_arr[0]["route_id"], route_id);
    assert_eq!(tasks_arr[0]["feed_id"], feed_id);
    assert_eq!(tasks_arr[0]["feed_title"], "Rust Release Blog");
    assert_eq!(tasks_arr[0]["entry_title"], "Announcing Rust 1.90");
}

#[tokio::test]
async fn outbox_expired_lease_recovery_and_notion_async_deferral() {
    let mock_notion = MockServer::start().await;
    let base_uri = mock_notion.uri();

    let h = TestHarness::with_builder(|d| {
        let notion = NotionSender::with_base_url(&base_uri, None)
            .expect("custom NotionSender must build")
            .with_async_poll_policy(Duration::from_millis(5), 0, 1);
        d.with_notion_sender(notion)
    })
    .await;

    let ds_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let cfg = ChannelConfig::Notion(NotionChannelConfig {
        integration_secret: "ntn_secret_reconcile_123456".to_string(),
    });
    let dest_cfg = DestinationConfig::Notion(NotionDestinationConfig {
        data_source_id: ds_id.to_string(),
        database_id: None,
        parent_page_id: None,
        column_mapping: NotionColumnMapping::standard(),
    });
    let channel =
        h.db.create_channel(&NewChannel {
            name: "Notion Inbox".to_string(),
            kind: ChannelKind::Notion,
            encrypted_config: h.master_key.encrypt_json(&cfg).unwrap(),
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
    let destination =
        h.db.create_destination(&NewDestination {
            channel_id: channel.id,
            name: "Inbox DB".to_string(),
            encrypted_config: h.master_key.encrypt_json(&dest_cfg).unwrap(),
            enabled: true,
        })
        .await
        .unwrap();

    let feed =
        h.db.create_feed(&NewFeed::new("https://example.com/feed.xml"))
            .await
            .unwrap();
    let route =
        h.db.create_route(&NewRoute {
            name: "All -> Notion".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: channel.id,
            destination_id: destination.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions::default(),
            enabled: true,
        })
        .await
        .unwrap();

    let fp1 = sha256_hex(b"orphaned-crash-entry");
    let entry1 = match h
        .db
        .insert_entry_if_new(&NewEntry {
            feed_id: feed.id,
            fingerprint_sha256: fp1.clone(),
            published_at: Some(now_unix()),
            discovered_at: now_unix(),
            title: Some("Crash Recovery Article".to_string()),
            canonical_url: Some("https://example.com/crash-article".to_string()),
            author: Some("Alice".to_string()),
            content_html: Some("<p>Recovered body</p>".to_string()),
            first_sentence: Some("Recovered body".to_string()),
            summary_text: Some("Recovered body".to_string()),
            media: vec![],
        })
        .await
        .unwrap()
    {
        feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
        _ => panic!("expected fresh entry"),
    };

    let task1 =
        h.db.enqueue_delivery_task(
            route.id,
            channel.id,
            destination.id,
            entry1.id,
            now_unix() - 120,
        )
        .await
        .unwrap()
        .unwrap();

    // Simulate a worker that crashed mid-flight after persisting `create_initiated: true`
    // and whose `delivering` lease expired 60 seconds ago (`lease_until < now`).
    let cp = DeliveryCheckpoint::Notion {
        create_initiated: true,
        async_task_id: None,
        page_id: None,
    };
    sqlx::query(
        "UPDATE delivery_tasks SET status = 'delivering', lease_until = ?1, attempt_count = 1, checkpoint_json = ?2 WHERE id = ?3",
    )
    .bind(now_unix() - 60)
    .bind(serde_json::to_string(&cp).unwrap())
    .bind(task1.id)
    .execute(h.db.write_pool())
    .await
    .unwrap();

    // Mock `POST /v1/data_sources/{ds_id}/query` finding the page by `FC-ID`; `POST /v1/pages` must NOT be called!
    Mock::given(method("POST"))
        .and(path(format!("/v1/data_sources/{ds_id}/query")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "results": [
                { "id": "page-reconciled-999", "in_trash": false }
            ]
        })))
        .expect(1)
        .mount(&mock_notion)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/pages"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&mock_notion)
        .await;

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());

    let updated_task1 = h.db.get_delivery_task(task1.id).await.unwrap().unwrap();
    assert_eq!(updated_task1.status, DeliveryTaskStatus::Delivered);
    assert_eq!(updated_task1.lease_until, None);
    assert_eq!(
        updated_task1.checkpoint().unwrap(),
        Some(DeliveryCheckpoint::Notion {
            create_initiated: true,
            async_task_id: None,
            page_id: Some("page-reconciled-999".to_string()),
        })
    );

    // Part B: Verify Notion `202 Accepted` async polling defers (`status = deferred`) without
    // burning `attempt_count`!
    mock_notion.reset().await;

    let fp2 = sha256_hex(b"async-202-entry");
    let entry2 = match h
        .db
        .insert_entry_if_new(&NewEntry {
            feed_id: feed.id,
            fingerprint_sha256: fp2,
            published_at: Some(now_unix()),
            discovered_at: now_unix(),
            title: Some("Long Async Article".to_string()),
            canonical_url: Some("https://example.com/async-article".to_string()),
            author: None,
            content_html: Some(format!("<p>{}</p>", "word ".repeat(6000))),
            first_sentence: None,
            summary_text: None,
            media: vec![],
        })
        .await
        .unwrap()
    {
        feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
        _ => panic!("expected fresh entry"),
    };

    let task2 =
        h.db.enqueue_delivery_task(route.id, channel.id, destination.id, entry2.id, now_unix())
            .await
            .unwrap()
            .unwrap();

    Mock::given(method("POST"))
        .and(path("/v1/pages"))
        .respond_with(ResponseTemplate::new(202).set_body_json(json!({
            "async_task_id": "async-job-42"
        })))
        .expect(1)
        .mount(&mock_notion)
        .await;

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let deferred_task2 = h.db.get_delivery_task(task2.id).await.unwrap().unwrap();
    assert_eq!(deferred_task2.status, DeliveryTaskStatus::Deferred);
    assert_eq!(
        deferred_task2.last_status_code,
        Some(202),
        "Notion 202 async deferral must persist status code 202"
    );
    assert_eq!(
        deferred_task2.attempt_count, 0,
        "202 Accepted async poll must not consume retry budget"
    );
    assert_eq!(
        deferred_task2.checkpoint().unwrap(),
        Some(DeliveryCheckpoint::Notion {
            create_initiated: true,
            async_task_id: Some("async-job-42".to_string()),
            page_id: None,
        })
    );
}

#[tokio::test]
async fn hourly_quota_and_pacing_defer_without_burning_attempt_count() {
    let mock_tg = MockServer::start().await;
    let h = TestHarness::new().await;
    h.dispatcher
        .reload_network_settings(NetSettings {
            outbound_proxy_url: None,
            ssrf_allowlist: vec!["127.0.0.1/32".to_string()],
        })
        .unwrap();

    Mock::given(method("POST"))
        .and(path_regex(r"^/bot.*/sendMessage$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 101 }
        })))
        .mount(&mock_tg)
        .await;

    let tg_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "999888777:quota_test_token_123456".to_string(),
        api_base_url: Some(mock_tg.uri()),
    });
    let tg_dest = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100555".to_string(),
        message_thread_id: None,
    });

    // `hourly_quota = 1`, zero pacing so the 2nd task specifically hits `hourly_quota`.
    let channel =
        h.db.create_channel(&NewChannel {
            name: "Quota TG".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: h.master_key.encrypt_json(&tg_cfg).unwrap(),
            credential_group_key: tg_cfg.credential_group_key(),
            capabilities_json: "{}".to_string(),
            min_interval_secs: 0,
            jitter_max_secs: 0,
            hourly_quota: Some(1),
            daily_quota: None,
            use_proxy: false,
            enabled: true,
        })
        .await
        .unwrap();
    let destination =
        h.db.create_destination(&NewDestination {
            channel_id: channel.id,
            name: "Quota Chat".to_string(),
            encrypted_config: h.master_key.encrypt_json(&tg_dest).unwrap(),
            enabled: true,
        })
        .await
        .unwrap();

    let feed =
        h.db.create_feed(&NewFeed::new("https://example.com/quota.xml"))
            .await
            .unwrap();
    let route =
        h.db.create_route(&NewRoute {
            name: "Compact Quota Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: channel.id,
            destination_id: destination.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::CompactCard,
                link_preview: true,
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();

    let mut task_ids = Vec::new();
    for idx in 1..=2 {
        let fp = sha256_hex(format!("quota-entry-{idx}").as_bytes());
        let entry = match h
            .db
            .insert_entry_if_new(&NewEntry {
                feed_id: feed.id,
                fingerprint_sha256: fp,
                published_at: Some(now_unix()),
                discovered_at: now_unix(),
                title: Some(format!("Quota Item #{idx}")),
                canonical_url: Some(format!("https://example.com/item-{idx}")),
                author: None,
                content_html: Some("<p>Hello quota</p>".to_string()),
                first_sentence: Some("Hello quota".to_string()),
                summary_text: Some("Hello quota".to_string()),
                media: vec![MediaAttachment {
                    url: "https://example.com/a.jpg".to_string(),
                    mime_type: Some("image/jpeg".to_string()),
                    kind: MediaAttachmentKind::Image,
                    length_bytes: None,
                    caption: None,
                    poster_url: None,
                }],
            })
            .await
            .unwrap()
        {
            feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
            _ => unreachable!(),
        };
        let t =
            h.db.enqueue_delivery_task(route.id, channel.id, destination.id, entry.id, now_unix())
                .await
                .unwrap()
                .unwrap();
        task_ids.push(t.id);
    }

    // 1st task delivers cleanly.
    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let first = h.db.get_delivery_task(task_ids[0]).await.unwrap().unwrap();
    assert_eq!(first.status, DeliveryTaskStatus::Delivered);
    assert_eq!(first.attempt_count, 1);

    // 2nd task hits `hourly_quota = 1` -> transitions to `deferred` with `attempt_count == 0`!
    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let second = h.db.get_delivery_task(task_ids[1]).await.unwrap().unwrap();
    assert_eq!(second.status, DeliveryTaskStatus::Deferred);
    assert_eq!(
        second.attempt_count, 0,
        "hourly quota deferral must NOT increment attempt_count"
    );
    assert!(
        second
            .diagnostic_log
            .as_deref()
            .unwrap_or("")
            .contains("hourly quota"),
        "unexpected diagnostic: {:?}",
        second.diagnostic_log
    );

    // Raise hourly_quota to 10 and enable `min_interval_secs = 60` + `jitter_max_secs = 10` to verify pacing deferral!
    h.db.update_channel(
        channel.id,
        &UpdateChannel {
            hourly_quota: Some(Some(10)),
            min_interval_secs: Some(60),
            jitter_max_secs: Some(10),
            ..UpdateChannel::default()
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE delivery_tasks SET next_attempt_at = ?1 WHERE id = ?2")
        .bind(now_unix() - 1)
        .bind(task_ids[1])
        .execute(h.db.write_pool())
        .await
        .unwrap();

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let paced = h.db.get_delivery_task(task_ids[1]).await.unwrap().unwrap();
    assert_eq!(paced.status, DeliveryTaskStatus::Deferred);
    assert_eq!(paced.attempt_count, 0);
    assert!(
        paced
            .diagnostic_log
            .as_deref()
            .unwrap_or("")
            .contains("pacing"),
        "expected pacing diagnostic, got: {:?}",
        paced.diagnostic_log
    );
}

#[tokio::test]
async fn downstream_429_shared_credential_group_cooldown_dead_letter_and_retry() {
    let mock_tg = MockServer::start().await;
    // Set `max_delivery_attempts = 2` so we can verify `retrying` -> `dead_letter` -> `POST /api/v1/tasks/retry`.
    let h = TestHarness::with_builder(|d| d.with_max_delivery_attempts(2)).await;
    h.dispatcher
        .reload_network_settings(NetSettings {
            outbound_proxy_url: None,
            ssrf_allowlist: vec!["127.0.0.1/32".to_string()],
        })
        .unwrap();
    let cookie = h.setup_admin_and_cookie().await;

    Mock::given(method("POST"))
        .and(path_regex(r"^/bot.*/sendMessage$"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests: retry after 45",
            "parameters": { "retry_after": 45 }
        })))
        .mount(&mock_tg)
        .await;

    // Two distinct channels sharing the exact same Telegram Bot token (`credential_group_key`).
    let cfg_a = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "555666777:shared_bot_token_for_group_lock".to_string(),
        api_base_url: Some(mock_tg.uri()),
    });
    let dest_cfg_a = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100111".to_string(),
        message_thread_id: None,
    });
    let cfg_b = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "555666777:shared_bot_token_for_group_lock".to_string(),
        api_base_url: Some(mock_tg.uri()),
    });
    let dest_cfg_b = DestinationConfig::Telegram(TelegramDestinationConfig {
        chat_id: "-100222".to_string(),
        message_thread_id: None,
    });
    assert_eq!(cfg_a.credential_group_key(), cfg_b.credential_group_key());

    let ch_a =
        h.db.create_channel(&NewChannel {
            name: "TG Group A".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: h.master_key.encrypt_json(&cfg_a).unwrap(),
            credential_group_key: cfg_a.credential_group_key(),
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
    let dest_a =
        h.db.create_destination(&NewDestination {
            channel_id: ch_a.id,
            name: "Dest A".to_string(),
            encrypted_config: h.master_key.encrypt_json(&dest_cfg_a).unwrap(),
            enabled: true,
        })
        .await
        .unwrap();

    let ch_b =
        h.db.create_channel(&NewChannel {
            name: "TG Group B".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: h.master_key.encrypt_json(&cfg_b).unwrap(),
            credential_group_key: cfg_b.credential_group_key(),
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
    let dest_b =
        h.db.create_destination(&NewDestination {
            channel_id: ch_b.id,
            name: "Dest B".to_string(),
            encrypted_config: h.master_key.encrypt_json(&dest_cfg_b).unwrap(),
            enabled: true,
        })
        .await
        .unwrap();

    let feed =
        h.db.create_feed(&NewFeed::new("https://example.com/rate-limit.xml"))
            .await
            .unwrap();
    let route_a =
        h.db.create_route(&NewRoute {
            name: "Route A".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch_a.id,
            destination_id: dest_a.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::CompactCard,
                link_preview: false,
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();
    let route_b =
        h.db.create_route(&NewRoute {
            name: "Route B".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch_b.id,
            destination_id: dest_b.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::CompactCard,
                link_preview: false,
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();

    let entry = match h
        .db
        .insert_entry_if_new(&NewEntry {
            feed_id: feed.id,
            fingerprint_sha256: sha256_hex(b"429-entry"),
            published_at: Some(now_unix()),
            discovered_at: now_unix(),
            title: Some("Rate Limited Post".to_string()),
            canonical_url: Some("https://example.com/429".to_string()),
            author: None,
            content_html: Some("<p>429 test</p>".to_string()),
            first_sentence: Some("429 test".to_string()),
            summary_text: Some("429 test".to_string()),
            media: vec![],
        })
        .await
        .unwrap()
    {
        feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
        _ => unreachable!(),
    };

    let task_a =
        h.db.enqueue_delivery_task(route_a.id, ch_a.id, dest_a.id, entry.id, now_unix())
            .await
            .unwrap()
            .unwrap();
    let _task_b =
        h.db.enqueue_delivery_task(route_b.id, ch_b.id, dest_b.id, entry.id, now_unix())
            .await
            .unwrap()
            .unwrap();

    // Attempt 1 on `ch_a`: receives 429 `retry_after: 45` -> transitions `task_a` to `retrying` AND
    // places BOTH `ch_a` and sibling `ch_b` into shared `credential_group_key` cooldown!
    let before = now_unix();
    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());

    let updated_a = h.db.get_delivery_task(task_a.id).await.unwrap().unwrap();
    assert_eq!(updated_a.status, DeliveryTaskStatus::Retrying);
    assert_eq!(updated_a.attempt_count, 1);
    assert_eq!(updated_a.last_status_code, Some(429));

    let refreshed_ch_a = h.db.get_channel(ch_a.id).await.unwrap().unwrap();
    let refreshed_ch_b = h.db.get_channel(ch_b.id).await.unwrap().unwrap();
    assert!(refreshed_ch_a.cooldown_until.unwrap() >= before + 45);
    assert_eq!(refreshed_ch_a.cooldown_until, refreshed_ch_b.cooldown_until);

    // Sibling `task_b` is NOT claimed while shared cooldown is active!
    assert!(!h.dispatcher.process_next_outbox_task().await.unwrap());

    // `GET /api/v1/overview` exposes both cooled-down channels in `active_cooldowns`.
    let (status, _, ov_body) = h
        .send(Method::GET, "/api/v1/overview", Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let ov = parse_json(&ov_body);
    assert_eq!(ov["active_cooldowns"].as_array().unwrap().len(), 2);

    // Fast-forward cooldown & `task_a.next_attempt_at` to simulate 45s elapsing -> Attempt 2 hits
    // `max_delivery_attempts = 2` and transitions `task_a` to `dead_letter`!
    sqlx::query("UPDATE channels SET cooldown_until = NULL")
        .execute(h.db.write_pool())
        .await
        .unwrap();
    sqlx::query("UPDATE delivery_tasks SET next_attempt_at = ?1 WHERE id = ?2")
        .bind(now_unix() - 5)
        .bind(task_a.id)
        .execute(h.db.write_pool())
        .await
        .unwrap();

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let dead_a = h.db.get_delivery_task(task_a.id).await.unwrap().unwrap();
    assert_eq!(dead_a.status, DeliveryTaskStatus::DeadLetter);
    assert_eq!(dead_a.attempt_count, 2);

    // `POST /api/v1/tasks/retry` with `all_dead_letter: true` requeues `task_a` cleanly!
    let (status, _, retry_body) = h
        .send(
            Method::POST,
            "/api/v1/tasks/retry",
            Some(&cookie),
            Some(json!({ "all_dead_letter": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&retry_body)["requeued_count"], 1);

    let requeued_a = h.db.get_delivery_task(task_a.id).await.unwrap().unwrap();
    assert_eq!(requeued_a.status, DeliveryTaskStatus::Queued);
    assert_eq!(requeued_a.attempt_count, 0);
}

#[tokio::test]
async fn maintenance_backup_gc_opml_mcp_tokens_and_scheduler_shutdown() {
    let mock_notion = MockServer::start().await;
    let base_uri = mock_notion.uri();
    let h = TestHarness::with_builder(|d| {
        let notion = NotionSender::with_base_url(&base_uri, None).unwrap();
        d.with_notion_sender(notion).with_loop_intervals(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
    })
    .await;
    let cookie = h.setup_admin_and_cookie().await;

    // 1. Spawn background scheduler loops and verify clean `CancellationToken` shutdown.
    let scheduler_handle = h.dispatcher.spawn();
    h.dispatcher.notify_poller();
    h.dispatcher.notify_outbox();
    h.dispatcher.notify_maintenance();
    tokio::time::sleep(Duration::from_millis(25)).await;
    scheduler_handle.shutdown().await;

    // 2. OPML import + export round-trip.
    let opml_input = r#"<?xml version="1.0" encoding="UTF-8"?>
    <opml version="2.0">
      <head><title>Subscriptions</title></head>
      <body>
        <outline text="Tech" title="Tech">
          <outline type="rss" text="Example Blog" title="Example Blog" xmlUrl="https://example.com/rss.xml" htmlUrl="https://example.com"/>
        </outline>
      </body>
    </opml>"#;

    let (status, _, import_body) = h
        .send(
            Method::POST,
            "/api/v1/feeds/opml/import",
            Some(&cookie),
            Some(json!({ "opml_xml": opml_input, "silent_init": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let imported = parse_json(&import_body);
    assert_eq!(imported["imported_count"], 1);
    assert_eq!(imported["feeds"][0]["tags"], json!(["Tech"]));
    let feed_id = imported["feeds"][0]["id"].as_i64().unwrap();

    let (status, headers, export_bytes) = h
        .send(
            Method::GET,
            "/api/v1/feeds/opml/export",
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/xml")
    );
    let exported_xml = String::from_utf8_lossy(&export_bytes);
    assert!(exported_xml.contains("https://example.com/rss.xml"));

    // 3. Notion `inspect-schema` reusing stored `channel_id` secret when `secret: ""`.
    let ds_id = "11111111-2222-3333-4444-555555555555";
    Mock::given(method("GET"))
        .and(path(format!("/v1/data_sources/{ds_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "data_source",
            "id": ds_id,
            "title": [{ "plain_text": "Reading List" }],
            "properties": {
                "Title": { "id": "title", "type": "title", "title": {} },
                "FC-ID": { "id": "fcid", "type": "rich_text", "rich_text": {} }
            }
        })))
        .expect(1)
        .mount(&mock_notion)
        .await;

    let (status, _, ch_body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "name": "Notion Vault",
                "kind": "notion",
                "config": {
                    "kind": "notion",
                    "integration_secret": "ntn_stored_secret_abcdef123456"
                },
                "initial_destination": {
                    "name": "Reading List",
                    "config": {
                        "kind": "notion",
                        "data_source_id": ds_id,
                        "column_mapping": NotionColumnMapping::standard()
                    },
                    "enabled": true
                },
                "min_interval_secs": 5,
                "jitter_max_secs": 2,
                "hourly_quota": null,
                "daily_quota": null,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let notion_ch_json = parse_json(&ch_body);
    let notion_ch_id = notion_ch_json["id"].as_i64().unwrap();
    let notion_dest_id = notion_ch_json["destinations"][0]["id"].as_i64().unwrap();

    let (status, _, inspect_body) = h
        .send(
            Method::POST,
            "/api/v1/channels/notion/inspect-schema",
            Some(&cookie),
            Some(json!({
                "secret": "",
                "channel_id": notion_ch_id,
                "data_source_or_db_id": ds_id,
                "patch_missing": false,
                "use_proxy": false
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&inspect_body)["ready"], true);

    // 4. MCP Token creation (`fc_mcp_<48 hex>`), listing (never exposing plaintext), and deletion.
    let (status, _, mcp_body) = h
        .send(
            Method::POST,
            "/api/v1/mcp-tokens",
            Some(&cookie),
            Some(json!({ "name": "Claude Desktop", "scope": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let mcp_created = parse_json(&mcp_body);
    let pt = mcp_created["plaintext_token"].as_str().unwrap();
    assert!(pt.starts_with("fc_mcp_"));
    assert_eq!(pt.len(), "fc_mcp_".len() + 48);
    assert!(
        mcp_created["client_config_json"]
            .as_str()
            .unwrap()
            .contains("http://localhost:8080/mcp")
    );
    let token_id = mcp_created["token"]["id"].as_i64().unwrap();

    let (status, _, list_mcp) = h
        .send(Method::GET, "/api/v1/mcp-tokens", Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&list_mcp).contains(pt));

    let (status, _, _) = h
        .send(
            Method::DELETE,
            &format!("/api/v1/mcp-tokens/{token_id}"),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // 5. `NOT EXISTS` Payload GC: purges expired unrouted/delivered entries while protecting in-flight tasks!
    let old_ts = now_unix() - (48 * 3600);
    let purgeable_entry = match h
        .db
        .insert_entry_if_new(&NewEntry {
            feed_id,
            fingerprint_sha256: sha256_hex(b"old-delivered-entry"),
            published_at: Some(old_ts),
            discovered_at: old_ts,
            title: Some("Old Delivered Entry".to_string()),
            canonical_url: Some("https://example.com/old-1".to_string()),
            author: None,
            content_html: Some("<p>Transient HTML to purge</p>".to_string()),
            first_sentence: None,
            summary_text: None,
            media: vec![],
        })
        .await
        .unwrap()
    {
        feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
        _ => unreachable!(),
    };

    let protected_entry = match h
        .db
        .insert_entry_if_new(&NewEntry {
            feed_id,
            fingerprint_sha256: sha256_hex(b"old-retrying-entry"),
            published_at: Some(old_ts),
            discovered_at: old_ts,
            title: Some("Old Retrying Entry".to_string()),
            canonical_url: Some("https://example.com/old-2".to_string()),
            author: None,
            content_html: Some("<p>Must stay intact until delivered</p>".to_string()),
            first_sentence: None,
            summary_text: None,
            media: vec![],
        })
        .await
        .unwrap()
    {
        feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
        _ => unreachable!(),
    };

    let route =
        h.db.create_route(&NewRoute {
            name: "Notion Route".to_string(),
            feed_ids: vec![feed_id],
            match_tags: vec![],
            channel_id: notion_ch_id,
            destination_id: notion_dest_id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions::default(),
            enabled: true,
        })
        .await
        .unwrap();

    let in_flight =
        h.db.enqueue_delivery_task(
            route.id,
            notion_ch_id,
            notion_dest_id,
            protected_entry.id,
            now_unix() + 600,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(in_flight.status, DeliveryTaskStatus::Queued);

    let (status, _, gc_body) = h
        .send(Method::POST, "/api/v1/maintenance/gc", Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&gc_body)["purged_entries"], 1);

    let after_purged = h.db.get_entry(purgeable_entry.id).await.unwrap().unwrap();
    assert!(after_purged.is_purged());
    assert!(after_purged.content_html.is_none());
    assert_eq!(after_purged.fingerprint_sha256.len(), 64);

    let after_protected = h.db.get_entry(protected_entry.id).await.unwrap().unwrap();
    assert!(!after_protected.is_purged());
    assert!(after_protected.content_html.is_some());

    // 6. `GET /api/v1/maintenance/backup` streams a valid `VACUUM INTO` SQLite 3 database snapshot
    // and cleans up its temporary file in `data_dir`.
    let (status, backup_headers, backup_bytes) = h
        .send(
            Method::GET,
            "/api/v1/maintenance/backup",
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        backup_headers.get(CONTENT_TYPE).unwrap().to_str().unwrap(),
        "application/octet-stream"
    );
    assert!(
        backup_headers
            .get(CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("feedcourier-snapshot-")
    );
    assert!(backup_bytes.len() > 4096);
    assert_eq!(&backup_bytes[..16], b"SQLite format 3\0");

    let lingering_temps: Vec<_> = std::fs::read_dir(&h.config.data_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".feedcourier-backup-")
        })
        .collect();
    assert!(
        lingering_temps.is_empty(),
        "temporary backup snapshot must be removed after streaming"
    );
}

#[tokio::test]
async fn poller_batch_channel_test_notion_init_db_and_crud_mutations() {
    let mock_srv = MockServer::start().await;
    let base_uri = mock_srv.uri();
    let h = TestHarness::with_builder(|d| {
        let notion = NotionSender::with_base_url(&base_uri, None).unwrap();
        d.with_notion_sender(notion)
    })
    .await;
    let cookie = h.setup_admin_and_cookie().await;

    // Allowlist loopback for local mock feed polling.
    let (status, _, _) = h
        .send(
            Method::PUT,
            "/api/v1/settings",
            Some(&cookie),
            Some(json!({
                "outbound_proxy_url": null,
                "ssrf_allowlist": ["127.0.0.1/32", "::1/128"]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // 1. `POST /api/v1/channels/notion/init-db` provisions 7-column Notion DB (`2026-03-11`).
    let parent_page_id = "22222222-3333-4444-5555-666666666666";
    Mock::given(method("POST"))
        .and(path("/v1/databases"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "database",
            "id": "db-created-123",
            "url": "https://www.notion.so/db-created-123",
            "data_sources": [
                { "id": "ds-created-456", "name": "FeedCourier Inbox" }
            ]
        })))
        .expect(1)
        .mount(&mock_srv)
        .await;

    let (status, _, init_body) = h
        .send(
            Method::POST,
            "/api/v1/channels/notion/init-db",
            Some(&cookie),
            Some(json!({
                "secret": "ntn_init_db_secret_987654",
                "parent_page_id": parent_page_id,
                "title": "My Inbox",
                "use_proxy": false
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let init_json = parse_json(&init_body);
    assert_eq!(init_json["database_id"], "db-created-123");
    assert_eq!(init_json["data_source_id"], "ds-created-456");

    // 2. `POST /api/v1/channels/{id}/test` on Telegram probes & persists capabilities + sends test msg.
    Mock::given(method("GET"))
        .and(path("/bot777:test_channel_secret_token/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": {
                "id": 777,
                "is_bot": true,
                "first_name": "TestBot",
                "username": "fc_test_bot"
            }
        })))
        .mount(&mock_srv)
        .await;

    Mock::given(method("POST"))
        .and(path("/bot777:test_channel_secret_token/sendRichMessage"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            if body.get("chat_id").is_none() {
                ResponseTemplate::new(400).set_body_json(json!({
                    "ok": false,
                    "error_code": 400,
                    "description": "Bad Request: chat_id is empty"
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "ok": true,
                    "result": { "message_id": 888 }
                }))
            }
        })
        .mount(&mock_srv)
        .await;

    let (status, _, tg_body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "name": "Test TG Channel",
                "kind": "telegram",
                "config": {
                    "kind": "telegram",
                    "bot_token": "777:test_channel_secret_token",
                    "api_base_url": base_uri
                },
                "initial_destination": {
                    "name": "Test Chat",
                    "config": {
                        "kind": "telegram",
                        "chat_id": "-100333"
                    },
                    "enabled": true
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "hourly_quota": null,
                "daily_quota": null,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let tg_json = parse_json(&tg_body);
    let ch_id = tg_json["id"].as_i64().unwrap();
    let dest_id = tg_json["destinations"][0]["id"].as_i64().unwrap();

    // Account-level test (`POST /api/v1/channels/{id}/test`)
    let (status, _, test_resp_body) = h
        .send(
            Method::POST,
            &format!("/api/v1/channels/{ch_id}/test"),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let test_resp = parse_json(&test_resp_body);
    assert_eq!(test_resp["ok"], true);
    assert_eq!(test_resp["capabilities"]["supports_rich_message"], true);

    // Destination-level test (`POST /api/v1/destinations/{id}/test`)
    let (status, _, dest_test_body) = h
        .send(
            Method::POST,
            &format!("/api/v1/destinations/{dest_id}/test"),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&dest_test_body)["ok"], true);

    // 3. `poll_due_feeds_once` + `POST /api/v1/feeds/{id}/poll` + PATCH/DELETE lifecycle.
    Mock::given(method("GET"))
        .and(path("/due.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/atom+xml")
                .set_body_string(format!(
                    r#"<?xml version="1.0" encoding="utf-8"?>
                    <feed xmlns="http://www.w3.org/2005/Atom">
                      <title>Atom Stream</title>
                      <id>urn:uuid:atom-stream-1</id>
                      <updated>2026-11-13T10:00:00Z</updated>
                      <entry>
                        <id>urn:uuid:item-1</id>
                        <title>Scheduled Poll Entry</title>
                        <link href="{base_uri}/item-1"/>
                        <updated>2026-11-13T10:00:00Z</updated>
                        <summary>Delivered via poll_due_feeds_once</summary>
                      </entry>
                    </feed>"#
                )),
        )
        .mount(&mock_srv)
        .await;

    let (status, _, r_body) = h
        .send(
            Method::POST,
            "/api/v1/routes",
            Some(&cookie),
            Some(json!({
                "name": "Atom Route",
                "feed_ids": [],
                "match_tags": [],
                "channel_id": ch_id,
                "include_keywords": [],
                "exclude_keywords": [],
                "include_regex": null,
                "exclude_regex": null,
                "options": { "telegram_mode": "rich_message", "link_preview": true },
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let route_id = parse_json(&r_body)["id"].as_i64().unwrap();

    // Insert feed via DB with `silent_init: false` and `next_poll_at <= now` so `poll_due_feeds_once` claims it.
    let mut due_feed = NewFeed::new(format!("{base_uri}/due.xml"));
    due_feed.silent_init = false;
    due_feed.next_poll_at = Some(now_unix() - 30);
    let feed = h.db.create_feed(&due_feed).await.unwrap();

    let polled_count = h.dispatcher.poll_due_feeds_once(10).await.unwrap();
    assert_eq!(polled_count, 1);
    assert_eq!(h.dispatcher.drain_due_outbox_tasks(10).await.unwrap(), 1);

    // Manual `POST /api/v1/feeds/{id}/poll` succeeds and deduplicates existing entry (`new_entries == 0`).
    let (status, _, poll_body) = h
        .send(
            Method::POST,
            &format!("/api/v1/feeds/{}/poll", feed.id),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&poll_body)["new_entries"], 0);

    // PATCH route, PATCH feed (`paused`), then DELETE route, feed, and channel.
    let (status, _, _) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/routes/{route_id}"),
            Some(&cookie),
            Some(json!({ "name": "Renamed Atom Route", "enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, paused_body) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/feeds/{}", feed.id),
            Some(&cookie),
            Some(json!({ "health_status": "paused", "title": "Custom Atom Title" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&paused_body)["health_status"], "paused");
    assert_eq!(parse_json(&paused_body)["title"], "Custom Atom Title");

    let (status, _, _) = h
        .send(
            Method::DELETE,
            &format!("/api/v1/routes/{route_id}"),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = h
        .send(
            Method::DELETE,
            &format!("/api/v1/feeds/{}", feed.id),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = h
        .send(
            Method::DELETE,
            &format!("/api/v1/channels/{ch_id}"),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn multi_destination_channel_shares_quotas_pacing_and_auto_naming() {
    let mock_tg = MockServer::start().await;
    let base_uri = mock_tg.uri();
    let h = TestHarness::new().await;
    let cookie = h.setup_admin_and_cookie().await;
    let (status, _, _) = h
        .send(
            Method::PUT,
            "/api/v1/settings",
            Some(&cookie),
            Some(json!({
                "outbound_proxy_url": null,
                "ssrf_allowlist": ["127.0.0.1/32", "::1/128"]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    Mock::given(method("GET"))
        .and(path("/bot888:shared_acct_tok/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "id": 888, "is_bot": true, "first_name": "SharedBot", "username": "shared_bot" }
        })))
        .mount(&mock_tg)
        .await;
    Mock::given(method("POST"))
        .and(path("/bot888:shared_acct_tok/sendRichMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: chat_id is empty"
        })))
        .mount(&mock_tg)
        .await;
    Mock::given(method("POST"))
        .and(path("/bot888:shared_acct_tok/getChat"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "id": -100111, "type": "supergroup", "title": "Group Alpha" }
        })))
        .mount(&mock_tg)
        .await;
    Mock::given(method("POST"))
        .and(path("/bot888:shared_acct_tok/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 505 }
        })))
        .mount(&mock_tg)
        .await;

    // 1. Create Telegram account without name -> auto-named `@shared_bot`, with `hourly_quota = 1`.
    let (status, _, ch_body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "kind": "telegram",
                "config": {
                    "kind": "telegram",
                    "bot_token": "888:shared_acct_tok",
                    "api_base_url": base_uri
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "hourly_quota": 1,
                "daily_quota": null,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let ch = parse_json(&ch_body);
    let channel_id = ch["id"].as_i64().unwrap();
    assert_eq!(ch["name"], "@shared_bot");
    assert_eq!(ch["destinations"].as_array().unwrap().len(), 0);

    // 2. Add Dest 1 without name -> auto-named `"Group Alpha"` via `getChat`.
    let (status, _, d1_body) = h
        .send(
            Method::POST,
            &format!("/api/v1/channels/{channel_id}/destinations"),
            Some(&cookie),
            Some(json!({
                "config": { "kind": "telegram", "chat_id": "-100111" },
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let d1 = parse_json(&d1_body);
    let d1_id = d1["id"].as_i64().unwrap();
    assert_eq!(d1["name"], "Group Alpha");

    // 3. Add Dest 2 with explicit name `"Group Beta"`.
    let (status, _, d2_body) = h
        .send(
            Method::POST,
            &format!("/api/v1/channels/{channel_id}/destinations"),
            Some(&cookie),
            Some(json!({
                "name": "Group Beta",
                "config": { "kind": "telegram", "chat_id": "-100222", "message_thread_id": 5 },
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let d2_id = parse_json(&d2_body)["id"].as_i64().unwrap();

    // 4. Route creation with ONLY `channel_id` must now fail with 400 (ambiguous: 2 destinations).
    let (status, _, _) = h
        .send(
            Method::POST,
            "/api/v1/routes",
            Some(&cookie),
            Some(json!({
                "name": "Ambiguous",
                "channel_id": channel_id,
                "options": { "telegram_mode": "compact_card" }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Create Route 1 -> Dest 1 and Route 2 -> Dest 2.
    let (status, _, r1_body) = h
        .send(
            Method::POST,
            "/api/v1/routes",
            Some(&cookie),
            Some(json!({
                "name": "Route Alpha",
                "destination_id": d1_id,
                "options": { "telegram_mode": "compact_card" }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let r1_id = parse_json(&r1_body)["id"].as_i64().unwrap();

    let (status, _, r2_body) = h
        .send(
            Method::POST,
            "/api/v1/routes",
            Some(&cookie),
            Some(json!({
                "name": "Route Beta",
                "destination_id": d2_id,
                "options": { "telegram_mode": "compact_card" }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let r2_id = parse_json(&r2_body)["id"].as_i64().unwrap();

    let feed =
        h.db.create_feed(&NewFeed::new("https://example.com/shared-quota.xml"))
            .await
            .unwrap();
    let entry = match h
        .db
        .insert_entry_if_new(&NewEntry {
            feed_id: feed.id,
            fingerprint_sha256: sha256_hex(b"shared-quota-entry"),
            published_at: Some(now_unix()),
            discovered_at: now_unix(),
            title: Some("Shared Rate Limit Post".to_string()),
            canonical_url: Some("https://example.com/shared-1".to_string()),
            author: None,
            content_html: Some("<p>Body</p>".to_string()),
            first_sentence: Some("Body".to_string()),
            summary_text: Some("Body".to_string()),
            media: vec![],
        })
        .await
        .unwrap()
    {
        feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
        _ => unreachable!(),
    };

    let t1 =
        h.db.enqueue_delivery_task(r1_id, channel_id, d1_id, entry.id, now_unix() - 2)
            .await
            .unwrap()
            .unwrap();
    let t2 =
        h.db.enqueue_delivery_task(r2_id, channel_id, d2_id, entry.id, now_unix() - 1)
            .await
            .unwrap()
            .unwrap();

    // 5. Task 1 delivers to Dest 1, consuming the shared account's hourly_quota = 1.
    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    assert_eq!(
        h.db.get_delivery_task(t1.id).await.unwrap().unwrap().status,
        DeliveryTaskStatus::Delivered
    );

    // 6. Task 2 targets Dest 2 under the SAME Channel Account -> MUST be deferred by shared hourly quota!
    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let t2_after_quota = h.db.get_delivery_task(t2.id).await.unwrap().unwrap();
    assert_eq!(t2_after_quota.status, DeliveryTaskStatus::Deferred);
    assert_eq!(t2_after_quota.attempt_count, 0);
    assert!(
        t2_after_quota
            .diagnostic_log
            .as_deref()
            .unwrap_or("")
            .contains("hourly quota"),
        "Dest 2 must share Dest 1's channel hourly_quota: {:?}",
        t2_after_quota.diagnostic_log
    );

    // 7. Raise hourly_quota to 10 and enable `min_interval_secs = 60` -> Task 2 MUST be deferred by shared pacing!
    h.db.update_channel(
        channel_id,
        &UpdateChannel {
            hourly_quota: Some(Some(10)),
            min_interval_secs: Some(60),
            ..UpdateChannel::default()
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE delivery_tasks SET next_attempt_at = ?1 WHERE id = ?2")
        .bind(now_unix() - 1)
        .bind(t2.id)
        .execute(h.db.write_pool())
        .await
        .unwrap();

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let t2_after_pacing = h.db.get_delivery_task(t2.id).await.unwrap().unwrap();
    assert_eq!(t2_after_pacing.status, DeliveryTaskStatus::Deferred);
    assert!(
        t2_after_pacing
            .diagnostic_log
            .as_deref()
            .unwrap_or("")
            .contains("pacing"),
        "Dest 2 must share Dest 1's channel pacing interval: {:?}",
        t2_after_pacing.diagnostic_log
    );

    // 8. Disabling Dest 2 prevents Task 2 from being claimed even after pacing is cleared.
    h.db.update_channel(
        channel_id,
        &UpdateChannel {
            min_interval_secs: Some(0),
            ..UpdateChannel::default()
        },
    )
    .await
    .unwrap();
    let (status, _, _) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/destinations/{d2_id}"),
            Some(&cookie),
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    sqlx::query("UPDATE delivery_tasks SET next_attempt_at = ?1 WHERE id = ?2")
        .bind(now_unix() - 1)
        .bind(t2.id)
        .execute(h.db.write_pool())
        .await
        .unwrap();
    assert!(
        !h.dispatcher.process_next_outbox_task().await.unwrap(),
        "disabled destination must not be claimed"
    );
}

#[tokio::test]
async fn qa_hardening_quota_ledger_route_sync_status_codes_channel_validation_and_media_referer() {
    use feedcourier::channels::telegram::MediaStreamFetcher as _;

    let mock_tg = MockServer::start().await;
    let mock_notion = MockServer::start().await;
    let notion_base = mock_notion.uri();
    let h = TestHarness::with_builder(|d| {
        let notion = NotionSender::with_base_url(&notion_base, None).unwrap();
        d.with_notion_sender(notion)
    })
    .await;
    let cookie = h.setup_admin_and_cookie().await;

    // -------------------------------------------------------------------------
    // 1. P1-01: Telegram SSRF guard rejects loopback `api_base_url` BEFORE allowlisting with 403.
    // -------------------------------------------------------------------------
    let (status, _, ssrf_body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "kind": "telegram",
                "config": {
                    "kind": "telegram",
                    "bot_token": "111:blocked_token",
                    "api_base_url": mock_tg.uri()
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(parse_json(&ssrf_body)["code"], "ssrf_blocked");

    // Allowlist `127.0.0.1/32` via hot-reloaded settings.
    let (status, _, _) = h
        .send(
            Method::PUT,
            "/api/v1/settings",
            Some(&cookie),
            Some(json!({
                "outbound_proxy_url": null,
                "ssrf_allowlist": ["127.0.0.1/32", "::1/128"]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // -------------------------------------------------------------------------
    // 2. P3-03: Telegram `getMe` 401 rejects creation; SMTP `password: null` clears password while
    //    omitting preserves it; SMTP leading empty recipient auto-names first non-empty email.
    // -------------------------------------------------------------------------
    Mock::given(method("GET"))
        .and(path("/bot999:bad_tok/getMe"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "ok": false,
            "error_code": 401,
            "description": "Unauthorized"
        })))
        .mount(&mock_tg)
        .await;

    let (status, _, _) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "kind": "telegram",
                "config": {
                    "kind": "telegram",
                    "bot_token": "999:bad_tok",
                    "api_base_url": mock_tg.uri()
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "invalid Telegram bot token must fail channel creation with 401"
    );

    // SMTP password clear vs preserve + leading empty recipient auto-naming.
    let (status, _, smtp_body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "kind": "smtp",
                "config": {
                    "kind": "smtp",
                    "host": "smtp.example.com",
                    "port": 587,
                    "username": "mailer@example.com",
                    "password": "initial-secret-password",
                    "security": "start_tls",
                    "from_address": "mailer@example.com"
                },
                "initial_destination": {
                    "config": {
                        "kind": "smtp",
                        "to_addresses": ["", "  ", "ops@example.com"]
                    },
                    "enabled": true
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let smtp_ch = parse_json(&smtp_body);
    let smtp_id = smtp_ch["id"].as_i64().unwrap();
    assert_eq!(smtp_ch["config"]["has_password"], true);
    assert_eq!(
        smtp_ch["destinations"][0]["name"], "o***s@example.com",
        "auto-naming must pick and mask the first non-empty trimmed SMTP recipient (zero plaintext PII)"
    );

    // PATCH omitting `password` preserves stored password.
    let (status, _, patch1) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/channels/{smtp_id}"),
            Some(&cookie),
            Some(json!({ "config": { "kind": "smtp", "port": 2525 } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&patch1)["config"]["has_password"], true);

    // PATCH with explicit `"password": null` clears stored password.
    let (status, _, patch2) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/channels/{smtp_id}"),
            Some(&cookie),
            Some(json!({ "config": { "kind": "smtp", "password": null } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&patch2)["config"]["has_password"], false);

    // -------------------------------------------------------------------------
    // 3. Notion `/v1/users/me` auto-naming + 0-destination `channel_id` fallback returns 400.
    // -------------------------------------------------------------------------
    Mock::given(method("GET"))
        .and(path("/v1/users/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "user",
            "id": "bot-user-1",
            "type": "bot",
            "name": "FeedCourier Workspace Bot"
        })))
        .expect(1)
        .mount(&mock_notion)
        .await;

    let (status, _, notion_body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "kind": "notion",
                "config": {
                    "kind": "notion",
                    "integration_secret": "ntn_autoname_secret_123456"
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let notion_ch = parse_json(&notion_body);
    let notion_ch_id = notion_ch["id"].as_i64().unwrap();
    assert_eq!(notion_ch["name"], "FeedCourier Workspace Bot");

    // 0-destination channel with `channel_id` fallback must fail cleanly with 400 Bad Request.
    let (status, _, _) = h
        .send(
            Method::POST,
            "/api/v1/routes",
            Some(&cookie),
            Some(json!({
                "name": "Zero Dest Route",
                "channel_id": notion_ch_id
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // -------------------------------------------------------------------------
    // 4. P2-05 (Quota ledger survives destination/route deletion & clear-cache) +
    //    P2-04 (Route destination switch repoints queued/deferred/retrying tasks & clears checkpoint) +
    //    P2-07 (Delivered clears stale >=400 status; quota deferral preserves prior failure log) +
    //    P3-01 (Disabled route tasks are NOT claimed; strictest sibling credential-group quota enforced).
    // -------------------------------------------------------------------------
    Mock::given(method("GET"))
        .and(path("/bot555:ledger_tok/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "id": 555, "is_bot": true, "username": "ledger_bot" }
        })))
        .mount(&mock_tg)
        .await;
    Mock::given(method("POST"))
        .and(path("/bot555:ledger_tok/sendRichMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: chat_id is empty"
        })))
        .mount(&mock_tg)
        .await;
    Mock::given(method("POST"))
        .and(path("/bot555:ledger_tok/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 601 }
        })))
        .mount(&mock_tg)
        .await;

    let (status, _, tg_a_body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "kind": "telegram",
                "config": {
                    "kind": "telegram",
                    "bot_token": "555:ledger_tok",
                    "api_base_url": mock_tg.uri()
                },
                "initial_destination": {
                    "name": "Dest One",
                    "config": { "kind": "telegram", "chat_id": "-1001" },
                    "enabled": true
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "hourly_quota": 1,
                "daily_quota": null,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let tg_a = parse_json(&tg_a_body);
    let tg_ch_id = tg_a["id"].as_i64().unwrap();
    let d1_id = tg_a["destinations"][0]["id"].as_i64().unwrap();

    // Add second destination under same channel.
    let (status, _, d2_body) = h
        .send(
            Method::POST,
            &format!("/api/v1/channels/{tg_ch_id}/destinations"),
            Some(&cookie),
            Some(json!({
                "name": "Dest Two",
                "config": { "kind": "telegram", "chat_id": "-1002" },
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let d2_id = parse_json(&d2_body)["id"].as_i64().unwrap();

    // Create a sibling channel with the SAME bot token and UNLIMITED quota (`hourly_quota: null`),
    // to prove P3-01 enforces the strictest sibling quota (`1`) across the credential group!
    let (status, _, sib_body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "name": "Sibling Unlimited",
                "kind": "telegram",
                "config": {
                    "kind": "telegram",
                    "bot_token": "555:ledger_tok",
                    "api_base_url": mock_tg.uri()
                },
                "initial_destination": {
                    "name": "Sibling Dest",
                    "config": { "kind": "telegram", "chat_id": "-1003" },
                    "enabled": true
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "hourly_quota": null,
                "daily_quota": null,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let sib = parse_json(&sib_body);
    let sib_ch_id = sib["id"].as_i64().unwrap();
    let sib_dest_id = sib["destinations"][0]["id"].as_i64().unwrap();

    let feed =
        h.db.create_feed(&NewFeed::new("https://example.com/ledger.xml"))
            .await
            .unwrap();
    let mut entries = Vec::new();
    for i in 1..=3 {
        let e = match h
            .db
            .insert_entry_if_new(&NewEntry {
                feed_id: feed.id,
                fingerprint_sha256: sha256_hex(format!("ledger-item-{i}").as_bytes()),
                published_at: Some(now_unix() - 10 + i),
                discovered_at: now_unix() - 10 + i,
                title: Some(format!("Ledger Item {i}")),
                canonical_url: Some(format!("https://example.com/l-{i}")),
                author: None,
                content_html: Some("<p>Body</p>".to_string()),
                first_sentence: Some("Body".to_string()),
                summary_text: Some("Body".to_string()),
                media: vec![],
            })
            .await
            .unwrap()
        {
            feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
            _ => unreachable!(),
        };
        entries.push(e);
    }

    let r1 =
        h.db.create_route(&NewRoute {
            name: "R1".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: tg_ch_id,
            destination_id: d1_id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::CompactCard,
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();
    let r_sib =
        h.db.create_route(&NewRoute {
            name: "R-Sibling".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: sib_ch_id,
            destination_id: sib_dest_id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::CompactCard,
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();

    // Deliver task 1 on `d1_id` -> consumes hourly_quota = 1 in `delivery_quota_ledger`.
    let t1 =
        h.db.enqueue_delivery_task(r1.id, tg_ch_id, d1_id, entries[0].id, now_unix() - 5)
            .await
            .unwrap()
            .unwrap();
    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    assert_eq!(
        h.db.get_delivery_task(t1.id).await.unwrap().unwrap().status,
        DeliveryTaskStatus::Delivered
    );

    // Delete `d1_id` without `?cascade=true` returns 409 Conflict listing referencing routes (v0.3.0 Q16).
    let (conflict_status, _, conflict_body) = h
        .send(
            Method::DELETE,
            &format!("/api/v1/destinations/{d1_id}"),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(conflict_status, StatusCode::CONFLICT);
    let conflict_json = parse_json(&conflict_body);
    assert_eq!(
        conflict_json["referencing_routes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Delete `d1_id` with `?cascade=true` (cascades `r1` and `t1`): ledger MUST preserve the quota count (`1`)!
    let (status, _, _) = h
        .send(
            Method::DELETE,
            &format!("/api/v1/destinations/{d1_id}?cascade=true"),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Enqueue task on sibling unlimited channel with a prior 502 error log & status code;
    // P2-05 + P3-01 must STILL defer it due to strictest credential-group quota = 1, AND
    // P2-07 must preserve the prior failure diagnostic in the deferred log!
    let t_sib =
        h.db.enqueue_delivery_task(
            r_sib.id,
            sib_ch_id,
            sib_dest_id,
            entries[1].id,
            now_unix() - 2,
        )
        .await
        .unwrap()
        .unwrap();
    h.db.mark_task_retrying(
        t_sib.id,
        now_unix() - 1,
        Some(502),
        Some(&DeliveryCheckpoint::Telegram {
            next_batch_offset: 1,
            sent_message_ids: vec![42],
            degraded_to_compact: false,
        }),
        "Upstream 502 Bad Gateway",
    )
    .await
    .unwrap();

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let deferred_sib = h.db.get_delivery_task(t_sib.id).await.unwrap().unwrap();
    assert_eq!(deferred_sib.status, DeliveryTaskStatus::Deferred);
    let diag = deferred_sib.diagnostic_log.as_deref().unwrap_or("");
    assert!(
        diag.contains("hourly quota") && diag.contains("Upstream 502 Bad Gateway"),
        "quota deferral must survive deleted destination, enforce sibling strictest quota, and preserve prior error log: {diag}"
    );

    // P2-04: Update `r_sib` target destination to `d2_id` via REST -> `t_sib` must atomically
    // repoint to `(tg_ch_id, d2_id)` with cleared checkpoint, `attempt_count = 0`, and `last_status_code = NULL`!
    let (status, _, _) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/routes/{}", r_sib.id),
            Some(&cookie),
            Some(json!({ "destination_id": d2_id })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let repointed = h.db.get_delivery_task(t_sib.id).await.unwrap().unwrap();
    assert_eq!(repointed.channel_id, tg_ch_id);
    assert_eq!(repointed.destination_id, d2_id);
    assert_eq!(repointed.checkpoint_json, None);
    assert_eq!(repointed.attempt_count, 0);
    assert_eq!(repointed.last_status_code, None);

    // P3-01: Disabling `r_sib` prevents `claim_next_delivery_task` from claiming `t_sib` at all!
    let (status, _, _) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/routes/{}", r_sib.id),
            Some(&cookie),
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        h.db.claim_next_delivery_task(now_unix() + 10, 60)
            .await
            .unwrap()
            .is_none(),
        "tasks belonging to a disabled route must not be claimed"
    );

    // P2-07: `mark_task_delivered` with `status_code = None` clears a stale `>= 400` status code.
    h.db.mark_task_retrying(t_sib.id, now_unix(), Some(503), None, "temp 503")
        .await
        .unwrap();
    let delivered_cleared =
        h.db.mark_task_delivered(t_sib.id, now_unix(), None, None, Some("delivered ok"))
            .await
            .unwrap();
    assert_eq!(
        delivered_cleared.last_status_code, None,
        "mark_task_delivered(None) must clear stale >=400 error codes"
    );

    // -------------------------------------------------------------------------
    // 5. P2-03: `ProtectedMediaFetcher` strips cross-origin Referer on redirect, synthesizes
    //    per-hop origin Referer, and sends browser-compatible User-Agent.
    // -------------------------------------------------------------------------
    let hop1 = MockServer::start().await;
    let hop2 = MockServer::start().await;
    let hop2_uri = hop2.uri();
    let hop1_uri = hop1.uri();
    let hop2_expected_referer = format!("{hop2_uri}/");

    Mock::given(method("GET"))
        .and(path("/redirect.jpg"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", format!("{hop2_uri}/final.jpg")),
        )
        .mount(&hop1)
        .await;
    Mock::given(method("GET"))
        .and(path("/final.jpg"))
        .respond_with(move |req: &wiremock::Request| {
            let referer = req
                .headers
                .get("referer")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let ua = req
                .headers
                .get("user-agent")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                referer, hop2_expected_referer,
                "cross-origin redirect must use hop-2 origin Referer, not hop-1 ({hop1_uri})"
            );
            assert!(
                ua.starts_with("Mozilla/5.0 (compatible; FeedCourier/"),
                "media fetcher must send browser-compatible User-Agent, got: {ua}"
            );
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/jpeg")
                .set_body_bytes(vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10])
        })
        .expect(1)
        .mount(&hop2)
        .await;

    let media = h
        .dispatcher
        .media_fetcher()
        .fetch_media(&format!("{}/redirect.jpg", hop1.uri()), 1024 * 1024, false)
        .await
        .expect("cross-origin redirected media fetch must succeed");
    assert_eq!(media.filename, "final.jpg");
}

#[tokio::test]
async fn qa_round2_in_flight_route_sync_deferral_chain_tz_wakeup_and_update_probe() {
    use chrono::Datelike as _;
    use feedcourier::db::models::UpdateRoute;

    let mock_tg = MockServer::start().await;
    let base_uri = mock_tg.uri();
    let h = TestHarness::new().await;
    let cookie = h.setup_admin_and_cookie().await;

    let (status, _, _) = h
        .send(
            Method::PUT,
            "/api/v1/settings",
            Some(&cookie),
            Some(json!({
                "outbound_proxy_url": null,
                "ssrf_allowlist": ["127.0.0.1/32", "::1/128"],
                "timezone": "UTC"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    Mock::given(method("GET"))
        .and(path("/bot777:good_tok/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "id": 777, "is_bot": true, "first_name": "GoodBot", "username": "good_r2_bot" }
        })))
        .mount(&mock_tg)
        .await;
    Mock::given(method("POST"))
        .and(path("/bot777:good_tok/sendRichMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: chat_id is empty"
        })))
        .mount(&mock_tg)
        .await;
    Mock::given(method("GET"))
        .and(path("/bot777:revoked_tok/getMe"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "ok": false,
            "error_code": 401,
            "description": "Unauthorized"
        })))
        .mount(&mock_tg)
        .await;

    let (status, _, ch_body) = h
        .send(
            Method::POST,
            "/api/v1/channels",
            Some(&cookie),
            Some(json!({
                "kind": "telegram",
                "config": {
                    "kind": "telegram",
                    "bot_token": "777:good_tok",
                    "api_base_url": base_uri
                },
                "initial_destination": {
                    "name": "Dest A",
                    "config": { "kind": "telegram", "chat_id": "-10010" },
                    "enabled": true
                },
                "min_interval_secs": 0,
                "jitter_max_secs": 0,
                "hourly_quota": null,
                "daily_quota": null,
                "use_proxy": false,
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let ch = parse_json(&ch_body);
    let ch_id = ch["id"].as_i64().unwrap();
    let d1_id = ch["destinations"][0]["id"].as_i64().unwrap();

    let (status, _, d2_body) = h
        .send(
            Method::POST,
            &format!("/api/v1/channels/{ch_id}/destinations"),
            Some(&cookie),
            Some(json!({
                "name": "Dest B",
                "config": { "kind": "telegram", "chat_id": "-10020" },
                "enabled": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let d2_id = parse_json(&d2_body)["id"].as_i64().unwrap();

    // -------------------------------------------------------------------------
    // 1. R2-07: `PATCH /api/v1/channels/{id}` with an invalid/revoked Telegram bot_token
    //    must reject with 401 Unauthorized without overwriting the stored token.
    // -------------------------------------------------------------------------
    let (status, _, _) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/channels/{ch_id}"),
            Some(&cookie),
            Some(json!({
                "config": { "kind": "telegram", "bot_token": "777:revoked_tok" }
            })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "updating Telegram bot_token to a 401 token must fail with 401"
    );
    let stored_ch = h.db.get_channel(ch_id).await.unwrap().unwrap();
    let decrypted_cfg: feedcourier::channels::ChannelConfig = h
        .master_key
        .decrypt_json(&stored_ch.encrypted_config)
        .unwrap();
    match decrypted_cfg {
        feedcourier::channels::ChannelConfig::Telegram(tg) => {
            assert_eq!(tg.bot_token, "777:good_tok");
        }
        other => panic!("expected Telegram config, got {other:?}"),
    }

    // Seed feed + entries for R2-02, R2-03, and R2-05 scenarios.
    let feed =
        h.db.create_feed(&NewFeed::new("https://example.com/r2.xml"))
            .await
            .unwrap();
    let mut entries = Vec::new();
    for i in 1..=9 {
        let e = match h
            .db
            .insert_entry_if_new(&NewEntry {
                feed_id: feed.id,
                fingerprint_sha256: sha256_hex(format!("r2-item-{i}").as_bytes()),
                published_at: Some(now_unix() - 20 + i),
                discovered_at: now_unix() - 20 + i,
                title: Some(format!("R2 Item {i}")),
                canonical_url: Some(format!("https://example.com/r2-{i}")),
                author: None,
                content_html: Some("<p>Body</p>".to_string()),
                first_sentence: Some("Body".to_string()),
                summary_text: Some("Body".to_string()),
                media: vec![],
            })
            .await
            .unwrap()
        {
            feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
            _ => unreachable!(),
        };
        entries.push(e);
    }

    // -------------------------------------------------------------------------
    // 2. R2-02: In-flight `delivering` tasks (retrying / deferred / expired lease) and
    //    `dead_letter` tasks (requeue by ID / requeue all) realign `(channel_id, destination_id)`
    //    and clear stale `checkpoint_json` + `last_status_code` when the route switched target.
    // -------------------------------------------------------------------------
    let route_sync =
        h.db.create_route(&NewRoute {
            name: "Sync Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch_id,
            destination_id: d1_id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions::default(),
            enabled: true,
        })
        .await
        .unwrap();

    let stale_cp = DeliveryCheckpoint::Telegram {
        next_batch_offset: 1,
        sent_message_ids: vec![99],
        degraded_to_compact: false,
    };
    let stale_cp_json = serde_json::to_string(&stale_cp).unwrap();

    let t_retry =
        h.db.enqueue_delivery_task(route_sync.id, ch_id, d1_id, entries[0].id, now_unix() - 5)
            .await
            .unwrap()
            .unwrap();
    let t_defer =
        h.db.enqueue_delivery_task(route_sync.id, ch_id, d1_id, entries[1].id, now_unix() - 4)
            .await
            .unwrap()
            .unwrap();
    let t_crash =
        h.db.enqueue_delivery_task(route_sync.id, ch_id, d1_id, entries[2].id, now_unix() - 3)
            .await
            .unwrap()
            .unwrap();
    let t_dl_id =
        h.db.enqueue_delivery_task(route_sync.id, ch_id, d1_id, entries[3].id, now_unix() - 2)
            .await
            .unwrap()
            .unwrap();
    let t_dl_all =
        h.db.enqueue_delivery_task(route_sync.id, ch_id, d1_id, entries[4].id, now_unix() - 1)
            .await
            .unwrap()
            .unwrap();

    // Put `t_retry`, `t_defer`, `t_crash` into `delivering` on `d1_id` with checkpoints.
    for tid in [t_retry.id, t_defer.id, t_crash.id] {
        sqlx::query(
            "UPDATE delivery_tasks SET status = 'delivering', attempt_count = 2, lease_until = ?1, checkpoint_json = ?2, last_status_code = 502 WHERE id = ?3",
        )
        .bind(now_unix() + 60)
        .bind(&stale_cp_json)
        .bind(tid)
        .execute(h.db.write_pool())
        .await
        .unwrap();
    }
    // Expire `t_crash`'s lease so `claim_next_delivery_task` reclaims it.
    sqlx::query("UPDATE delivery_tasks SET lease_until = ?1 WHERE id = ?2")
        .bind(now_unix() - 10)
        .bind(t_crash.id)
        .execute(h.db.write_pool())
        .await
        .unwrap();
    // Put `t_dl_id` and `t_dl_all` into `dead_letter` on `d1_id` with checkpoints.
    h.db.mark_task_dead_letter(
        t_dl_id.id,
        now_unix(),
        Some(400),
        Some(&stale_cp),
        "bad chat",
    )
    .await
    .unwrap();
    h.db.mark_task_dead_letter(
        t_dl_all.id,
        now_unix(),
        Some(400),
        Some(&stale_cp),
        "bad chat",
    )
    .await
    .unwrap();

    // Switch `route_sync` from `d1_id` to `d2_id` via REST API.
    let (status, _, _) = h
        .send(
            Method::PATCH,
            &format!("/api/v1/routes/{}", route_sync.id),
            Some(&cookie),
            Some(json!({ "destination_id": d2_id })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Active `delivering` lease stays untouched until it transitions out.
    assert_eq!(
        h.db.get_delivery_task(t_retry.id)
            .await
            .unwrap()
            .unwrap()
            .destination_id,
        d1_id
    );

    // Transitioning `t_retry` -> `retrying` aligns to `d2_id` and clears checkpoint/attempts/status.
    let retried =
        h.db.mark_task_retrying(
            t_retry.id,
            now_unix() + 600,
            Some(503),
            Some(&stale_cp),
            "transient 503",
        )
        .await
        .unwrap();
    assert_eq!(retried.destination_id, d2_id);
    assert_eq!(retried.checkpoint_json, None);
    assert_eq!(retried.attempt_count, 0);
    assert_eq!(retried.last_status_code, None);

    // Transitioning `t_defer` -> `deferred` aligns to `d2_id` and clears checkpoint/attempts/status.
    let deferred =
        h.db.mark_task_deferred(
            t_defer.id,
            now_unix() + 600,
            Some(202),
            Some(&stale_cp),
            "deferred",
        )
        .await
        .unwrap();
    assert_eq!(deferred.destination_id, d2_id);
    assert_eq!(deferred.checkpoint_json, None);
    assert_eq!(deferred.attempt_count, 0);
    assert_eq!(deferred.last_status_code, None);

    // Reclaiming crashed `t_crash` aligns to `d2_id`, clears checkpoint/status, and resets attempt_count to 1.
    let reclaimed =
        h.db.claim_next_delivery_task(now_unix(), 60)
            .await
            .unwrap()
            .expect("expired lease must be reclaimed");
    assert_eq!(reclaimed.id, t_crash.id);
    assert_eq!(reclaimed.destination_id, d2_id);
    assert_eq!(reclaimed.checkpoint_json, None);
    assert_eq!(reclaimed.last_status_code, None);
    assert_eq!(reclaimed.attempt_count, 1);
    // Park `t_crash` out of the way so it doesn't interfere with later steps.
    h.db.mark_task_delivered(t_crash.id, now_unix(), Some(200), None, None)
        .await
        .unwrap();

    // Requeueing `t_dl_id` by ID aligns to `d2_id` and clears stale checkpoint & status code.
    assert_eq!(
        h.db.requeue_tasks_by_ids(&[t_dl_id.id], now_unix() + 600)
            .await
            .unwrap(),
        1
    );
    let rq_one = h.db.get_delivery_task(t_dl_id.id).await.unwrap().unwrap();
    assert_eq!(rq_one.status, DeliveryTaskStatus::Queued);
    assert_eq!(rq_one.destination_id, d2_id);
    assert_eq!(rq_one.checkpoint_json, None);
    assert_eq!(rq_one.last_status_code, None);

    // Requeueing all `dead_letter` tasks aligns `t_dl_all` to `d2_id` and clears stale checkpoint & status code.
    assert_eq!(
        h.db.requeue_all_dead_letter_tasks(now_unix() + 600)
            .await
            .unwrap(),
        1
    );
    let rq_all = h.db.get_delivery_task(t_dl_all.id).await.unwrap().unwrap();
    assert_eq!(rq_all.status, DeliveryTaskStatus::Queued);
    assert_eq!(rq_all.destination_id, d2_id);
    assert_eq!(rq_all.checkpoint_json, None);
    assert_eq!(rq_all.last_status_code, None);

    // Disable `route_sync` so its parked tasks do not interfere with R2-03 & R2-05.
    h.db.update_route(
        route_sync.id,
        &UpdateRoute {
            enabled: Some(false),
            ..UpdateRoute::default()
        },
    )
    .await
    .unwrap();

    // -------------------------------------------------------------------------
    // 3. R2-03: Chained cross-type deferrals (window closed -> hourly quota) preserve prior
    //    HTTP errors (without stripping trailing `)`) AND non-HTTP transient errors (`status_code = None`),
    //    while never wrapping benign prior deferrals.
    // -------------------------------------------------------------------------
    let today_wd = u8::try_from(chrono::Utc::now().weekday().number_from_monday()).unwrap_or(1);
    let closed_wd = (today_wd % 7) + 1;

    let route_diag =
        h.db.create_route(&NewRoute {
            name: "Diag Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch_id,
            destination_id: d2_id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                active_weekdays: vec![closed_wd],
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();

    // 3a) HTTP 502 ending in `)` survives window deferral -> hourly quota deferral intact.
    let t_http_err =
        h.db.enqueue_delivery_task(route_diag.id, ch_id, d2_id, entries[5].id, now_unix() - 5)
            .await
            .unwrap()
            .unwrap();
    let _ = h.db.claim_next_delivery_task(now_unix(), 60).await.unwrap();
    h.db.mark_task_retrying(
        t_http_err.id,
        now_unix() - 1,
        Some(502),
        None,
        "Upstream 502 (Bad Gateway)",
    )
    .await
    .unwrap();

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let after_win =
        h.db.get_delivery_task(t_http_err.id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(after_win.status, DeliveryTaskStatus::Deferred);
    assert_eq!(
        after_win.diagnostic_log.as_deref(),
        Some(
            "Route delivery window closed; deferred to the next allowed window (previous: Upstream 502 (Bad Gateway))"
        )
    );

    // Open schedule and trigger hourly quota deferral (`t_crash` already recorded 1 delivery in
    // `delivery_quota_ledger`, so `hourly_quota = 1` is immediately saturated) -> must keep exact
    // `(previous: Upstream 502 (Bad Gateway))`.
    h.db.update_route(
        route_diag.id,
        &UpdateRoute {
            options: Some(RouteOptions::default()),
            ..UpdateRoute::default()
        },
    )
    .await
    .unwrap();
    h.db.update_channel(
        ch_id,
        &UpdateChannel {
            hourly_quota: Some(Some(1)),
            ..UpdateChannel::default()
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE delivery_tasks SET next_attempt_at = ?1 WHERE id = ?2")
        .bind(now_unix() - 1)
        .bind(t_http_err.id)
        .execute(h.db.write_pool())
        .await
        .unwrap();

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let after_quota =
        h.db.get_delivery_task(t_http_err.id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(after_quota.status, DeliveryTaskStatus::Deferred);
    let quota_diag = after_quota.diagnostic_log.as_deref().unwrap_or("");
    assert!(
        quota_diag.contains("Channel hourly quota reached")
            && quota_diag.ends_with("(previous: Upstream 502 (Bad Gateway))"),
        "chained deferral must keep exact trailing parenthesis & original error: {quota_diag}"
    );
    // Park `t_http_err`.
    sqlx::query("UPDATE delivery_tasks SET next_attempt_at = ?1 WHERE id = ?2")
        .bind(now_unix() + 7200)
        .bind(t_http_err.id)
        .execute(h.db.write_pool())
        .await
        .unwrap();

    // 3b) Non-HTTP transient failure (`last_status_code = None`) is also preserved across deferral.
    let t_net_err =
        h.db.enqueue_delivery_task(route_diag.id, ch_id, d2_id, entries[6].id, now_unix() - 5)
            .await
            .unwrap()
            .unwrap();
    let claimed_net =
        h.db.claim_next_delivery_task(now_unix(), 60)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(claimed_net.id, t_net_err.id);
    h.db.mark_task_retrying(
        t_net_err.id,
        now_unix() - 1,
        None,
        None,
        "SMTP connect timeout (10s)",
    )
    .await
    .unwrap();

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let net_deferred = h.db.get_delivery_task(t_net_err.id).await.unwrap().unwrap();
    let net_diag = net_deferred.diagnostic_log.as_deref().unwrap_or("");
    assert!(
        net_diag.contains("Channel hourly quota reached")
            && net_diag.ends_with("(previous: SMTP connect timeout (10s))"),
        "non-HTTP transient error (status_code=None) must be preserved across deferrals: {net_diag}"
    );

    // -------------------------------------------------------------------------
    // 4. R2-05: Changing global system timezone via `PUT /api/v1/settings` pulls forward
    //    `queued`/`deferred` tasks on scheduled routes inheriting the system timezone, while
    //    leaving routes with an explicit `options.timezone` untouched.
    // -------------------------------------------------------------------------
    let route_inherit =
        h.db.create_route(&NewRoute {
            name: "Inherit TZ Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch_id,
            destination_id: d2_id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                timezone: None,
                active_windows: vec![feedcourier::channels::DeliveryTimeWindow {
                    start: "08:00".to_string(),
                    end: "09:00".to_string(),
                }],
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();

    let route_explicit =
        h.db.create_route(&NewRoute {
            name: "Explicit TZ Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch_id,
            destination_id: d2_id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                timezone: Some("Asia/Tokyo".to_string()),
                active_windows: vec![feedcourier::channels::DeliveryTimeWindow {
                    start: "08:00".to_string(),
                    end: "09:00".to_string(),
                }],
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();

    let far_future = now_unix() + 7200;
    let t_inherit =
        h.db.enqueue_delivery_task(route_inherit.id, ch_id, d2_id, entries[7].id, far_future)
            .await
            .unwrap()
            .unwrap();
    let t_explicit =
        h.db.enqueue_delivery_task(route_explicit.id, ch_id, d2_id, entries[8].id, far_future)
            .await
            .unwrap()
            .unwrap();

    let (status, _, _) = h
        .send(
            Method::PUT,
            "/api/v1/settings",
            Some(&cookie),
            Some(json!({ "timezone": "America/New_York" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let inherit_after = h.db.get_delivery_task(t_inherit.id).await.unwrap().unwrap();
    let explicit_after =
        h.db.get_delivery_task(t_explicit.id)
            .await
            .unwrap()
            .unwrap();
    assert!(
        inherit_after.next_attempt_at <= now_unix() + 5,
        "system timezone change must pull forward scheduled tasks inheriting system timezone (got {})",
        inherit_after.next_attempt_at
    );
    assert_eq!(
        explicit_after.next_attempt_at, far_future,
        "routes with explicit timezone override must not be disturbed by system timezone changes"
    );
}

#[tokio::test]
async fn v031_outbox_reclaim_orphaned_deliveries_and_cancellable_drain() {
    use feedcourier::channels::DeliveryCheckpoint;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request as WiremockRequest, Respond, ResponseTemplate};

    let h = TestHarness::new().await;
    h.dispatcher
        .reload_network_settings(NetSettings {
            outbound_proxy_url: None,
            ssrf_allowlist: vec!["127.0.0.1/32".to_string()],
        })
        .unwrap();
    let tg_mock = MockServer::start().await;

    let cancel = CancellationToken::new();
    let cancel_for_mock = cancel.clone();
    let tg_hits = Arc::new(AtomicUsize::new(0));
    let tg_hits_for_mock = Arc::clone(&tg_hits);

    struct CancelAfterFirst(CancellationToken, Arc<AtomicUsize>);
    impl Respond for CancelAfterFirst {
        fn respond(&self, _req: &WiremockRequest) -> ResponseTemplate {
            let n = self.1.fetch_add(1, Ordering::SeqCst) + 1;
            // Simulate SIGTERM arriving while task #1 is mid-flight: task #1 finishes cleanly,
            // and the drain loop must stop before claiming task #2.
            if n == 1 {
                self.0.cancel();
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": { "message_id": 1000 + n }
            }))
        }
    }

    Mock::given(method("POST"))
        .and(path("/botTOK_RECLAIM/sendMessage"))
        .respond_with(CancelAfterFirst(cancel_for_mock, tg_hits_for_mock))
        .mount(&tg_mock)
        .await;

    let ch =
        h.db.create_channel(&NewChannel {
            name: "Reclaim TG".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: h
                .master_key
                .encrypt_json(&ChannelConfig::Telegram(TelegramChannelConfig {
                    bot_token: "TOK_RECLAIM".to_string(),
                    api_base_url: Some(tg_mock.uri()),
                }))
                .unwrap(),
            credential_group_key: "tg:reclaim".to_string(),
            capabilities_json: json!({ "supports_rich_message": false }).to_string(),
            min_interval_secs: 0,
            jitter_max_secs: 0,
            hourly_quota: None,
            daily_quota: None,
            use_proxy: false,
            enabled: true,
        })
        .await
        .unwrap();
    let dest =
        h.db.create_destination(&NewDestination {
            channel_id: ch.id,
            name: "Reclaim Chat".to_string(),
            encrypted_config: h
                .master_key
                .encrypt_json(&DestinationConfig::Telegram(TelegramDestinationConfig {
                    chat_id: "-100123".to_string(),
                    message_thread_id: None,
                }))
                .unwrap(),
            enabled: true,
        })
        .await
        .unwrap();
    let feed =
        h.db.create_feed(&NewFeed::new("https://reclaim.example/rss"))
            .await
            .unwrap();
    let route =
        h.db.create_route(&NewRoute {
            name: "Reclaim Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch.id,
            destination_id: dest.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::CompactCard,
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();

    let now = now_unix();
    let mut entries = Vec::new();
    for i in 0..4 {
        let e = match h
            .db
            .insert_entry_if_new(&NewEntry {
                feed_id: feed.id,
                fingerprint_sha256: sha256_hex(format!("reclaim-fp-{i}").as_bytes()),
                published_at: Some(now - 100 + i),
                discovered_at: now - 100 + i,
                title: Some(format!("Article #{i}")),
                canonical_url: Some(format!("https://reclaim.example/posts/{i}")),
                author: None,
                content_html: Some(format!("<p>Body #{i}</p>")),
                first_sentence: Some(format!("Body #{i}")),
                summary_text: Some(format!("Body #{i}")),
                media: vec![],
            })
            .await
            .unwrap()
        {
            feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
            _ => unreachable!(),
        };
        entries.push(e);
    }

    // Part 1: Simulate an unclean shutdown leaving an active `delivering` task with 120s lease
    // and an in-progress checkpoint.
    let orphan =
        h.db.enqueue_delivery_task(route.id, ch.id, dest.id, entries[0].id, now - 10)
            .await
            .unwrap()
            .unwrap();
    let claimed =
        h.db.claim_next_delivery_task(now, 120)
            .await
            .unwrap()
            .expect("claim orphan");
    assert_eq!(claimed.id, orphan.id);
    assert_eq!(claimed.status, DeliveryTaskStatus::Delivering);
    let saved_cp = DeliveryCheckpoint::Telegram {
        sent_message_ids: vec![77],
        next_batch_offset: 1,
        degraded_to_compact: false,
    };
    h.db.save_task_checkpoint_typed(orphan.id, &saved_cp)
        .await
        .unwrap();

    // Before startup reclaim, task cannot be claimed while its 120s lease is still in the future.
    assert!(
        h.db.claim_next_delivery_task(now, 120)
            .await
            .unwrap()
            .is_none(),
        "delivering task with future lease must not be claimed before startup reclaim"
    );

    // Startup reclaim immediately expires the orphaned lease while preserving checkpoint & attempts.
    let reclaimed_count = h.db.reclaim_orphaned_deliveries(now).await.unwrap();
    assert_eq!(reclaimed_count, 1);
    let reclaimed =
        h.db.claim_next_delivery_task(now, 120)
            .await
            .unwrap()
            .expect("reclaimed orphan must be immediately claimable");
    assert_eq!(reclaimed.id, orphan.id);
    assert_eq!(reclaimed.checkpoint().unwrap(), Some(saved_cp));
    assert_eq!(
        reclaimed.attempt_count, 2,
        "attempt_count must preserve prior attempts and increment on re-claim"
    );

    // Mark orphan delivered so Part 2 tests clean cancellation on 3 fresh queued tasks.
    h.db.mark_task_delivered(orphan.id, now, Some(200), None, None)
        .await
        .unwrap();

    // Part 2: Enqueue 3 due tasks; cancel mid-flight during task #1 -> drain stops at 1.
    let mut queued_ids = Vec::new();
    for entry in &entries[1..4] {
        let t =
            h.db.enqueue_delivery_task(route.id, ch.id, dest.id, entry.id, now - 5)
                .await
                .unwrap()
                .unwrap();
        queued_ids.push(t.id);
    }

    let processed = h
        .dispatcher
        .drain_due_outbox_tasks_cancellable(10, &cancel)
        .await
        .unwrap();
    assert_eq!(
        processed, 1,
        "drain must finish the in-flight task and stop before claiming the next after cancellation"
    );
    assert_eq!(tg_hits.load(Ordering::SeqCst), 1);

    assert_eq!(
        h.db.get_delivery_task(queued_ids[0])
            .await
            .unwrap()
            .unwrap()
            .status,
        DeliveryTaskStatus::Delivered
    );
    assert_eq!(
        h.db.get_delivery_task(queued_ids[1])
            .await
            .unwrap()
            .unwrap()
            .status,
        DeliveryTaskStatus::Queued,
        "task #2 must remain queued after cancellation"
    );
    assert_eq!(
        h.db.get_delivery_task(queued_ids[2])
            .await
            .unwrap()
            .unwrap()
            .status,
        DeliveryTaskStatus::Queued,
        "task #3 must remain queued after cancellation"
    );
}

#[tokio::test]
async fn api_dead_letter_ignore_delete_and_entry_inspector_endpoints() {
    let h = TestHarness::new().await;
    let cookie = h.setup_admin_and_cookie().await;
    let now = now_unix();

    let feed =
        h.db.create_feed(&NewFeed {
            url: "https://api-dl.example.com/feed.xml".to_string(),
            title: "API Dead-Letter Feed".to_string(),
            site_url: Some("https://api-dl.example.com".to_string()),
            favicon_url: None,
            tags: vec![],
            poll_interval_secs: 1800,
            fetch_full_content: false,
            use_proxy: false,
            silent_init: false,
            next_poll_at: None,
        })
        .await
        .unwrap();
    let cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "123:api_dl".to_string(),
        api_base_url: None,
    });
    let ch =
        h.db.create_channel(&NewChannel {
            name: "TG".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: h.master_key.encrypt_json(&cfg).unwrap(),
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
    let dest =
        h.db.create_destination(&NewDestination {
            channel_id: ch.id,
            name: "Main Chat".to_string(),
            encrypted_config: h
                .master_key
                .encrypt_json(&DestinationConfig::Telegram(TelegramDestinationConfig {
                    chat_id: "-1001".to_string(),
                    message_thread_id: None,
                }))
                .unwrap(),
            enabled: true,
        })
        .await
        .unwrap();
    let route =
        h.db.create_route(&NewRoute {
            name: "Route A".to_string(),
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

    let mut task_ids = Vec::new();
    for idx in 1..=3 {
        let entry = match h
            .db
            .insert_entry_if_new(&NewEntry {
                feed_id: feed.id,
                fingerprint_sha256: sha256_hex(format!("api-dl-{idx}").as_bytes()),
                published_at: Some(now - 120),
                discovered_at: now - 60,
                title: Some(format!("Dead Post #{idx}")),
                canonical_url: Some(format!("https://api-dl.example.com/posts/{idx}")),
                author: Some("Jane Doe".to_string()),
                content_html: Some(format!("<p>Detailed HTML body #{idx}</p>")),
                first_sentence: Some(format!("Detailed HTML body #{idx}")),
                summary_text: Some(format!("Summary #{idx}")),
                media: vec![MediaAttachment {
                    url: format!("https://video.example.com/{idx}/playlist.m3u8"),
                    mime_type: Some("application/x-mpegURL".to_string()),
                    kind: MediaAttachmentKind::Video,
                    length_bytes: None,
                    caption: None,
                    poster_url: Some(format!("https://video.example.com/{idx}/poster.jpg")),
                }],
            })
            .await
            .unwrap()
        {
            feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
            _ => unreachable!(),
        };
        let t =
            h.db.enqueue_delivery_task(route.id, ch.id, dest.id, entry.id, now)
                .await
                .unwrap()
                .unwrap();
        h.db.mark_task_dead_letter(t.id, now, Some(400), None, "simulated 400")
            .await
            .unwrap();
        task_ids.push(t.id);
    }

    // 1. Inspect RSS entry metadata for task #1
    let (st, _, raw) = h
        .send(
            Method::GET,
            &format!("/api/v1/tasks/{}/entry", task_ids[0]),
            Some(&cookie),
            None,
        )
        .await;
    let insp = parse_json(&raw);
    assert_eq!(st, StatusCode::OK, "{insp}");
    assert_eq!(insp["title"], "Dead Post #1");
    assert_eq!(insp["author"], "Jane Doe");
    assert_eq!(insp["feed_title"], "API Dead-Letter Feed");
    assert_eq!(insp["feed_url"], "https://api-dl.example.com/feed.xml");
    assert_eq!(insp["payload_purged"], false);
    assert_eq!(
        insp["media"][0]["poster_url"],
        "https://video.example.com/1/poster.jpg"
    );

    // 2. Ignore task #1 by ID
    let (st, _, raw) = h
        .send(
            Method::POST,
            "/api/v1/tasks/ignore",
            Some(&cookie),
            Some(json!({ "task_ids": [task_ids[0]] })),
        )
        .await;
    let ig = parse_json(&raw);
    assert_eq!(st, StatusCode::OK, "{ig}");
    assert_eq!(ig["ignored_count"], 1);

    let (st, _, raw) = h
        .send(
            Method::GET,
            "/api/v1/tasks?status=ignored",
            Some(&cookie),
            None,
        )
        .await;
    let ignored_list = parse_json(&raw);
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ignored_list.as_array().unwrap().len(), 1);
    assert_eq!(ignored_list[0]["id"], task_ids[0]);

    // 3. Delete remaining dead_letter tasks via `all_dead_letter: true` (keeping ignored task #1)
    let (st, _, raw) = h
        .send(
            Method::POST,
            "/api/v1/tasks/delete",
            Some(&cookie),
            Some(json!({ "all_dead_letter": true })),
        )
        .await;
    let del1 = parse_json(&raw);
    assert_eq!(st, StatusCode::OK, "{del1}");
    assert_eq!(del1["deleted_count"], 2);

    // 4. Delete ignored task #1 via `include_ignored: true`
    let (st, _, raw) = h
        .send(
            Method::POST,
            "/api/v1/tasks/delete",
            Some(&cookie),
            Some(json!({ "all_dead_letter": true, "include_ignored": true })),
        )
        .await;
    let del2 = parse_json(&raw);
    assert_eq!(st, StatusCode::OK, "{del2}");
    assert_eq!(del2["deleted_count"], 1);

    let (st, _, raw) = h
        .send(Method::GET, "/api/v1/tasks", Some(&cookie), None)
        .await;
    let remaining = parse_json(&raw);
    assert_eq!(st, StatusCode::OK);
    assert!(remaining.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn poison_task_guards_isolate_delivery_panics_and_break_restart_crash_loops() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use feedcourier::channels::telegram::{FetchedMedia, MediaStreamFetcher, TelegramSender};
    use feedcourier::error::AppResult;

    struct PanickingMediaFetcher {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MediaStreamFetcher for PanickingMediaFetcher {
        async fn fetch_media(
            &self,
            _url: &str,
            _max_bytes: usize,
            _use_proxy: bool,
        ) -> AppResult<FetchedMedia> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            panic!("simulated internal panic during media delivery");
        }
    }

    let mock_tg = MockServer::start().await;
    let fetch_calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Arc::new(PanickingMediaFetcher {
        calls: Arc::clone(&fetch_calls),
    });

    let h = TestHarness::with_builder(|d| {
        d.with_max_delivery_attempts(2).with_telegram_sender(
            TelegramSender::with_media_fetcher(fetcher)
                .with_ssrf_allowlist(&["127.0.0.1/32"])
                .expect("allowlist"),
        )
    })
    .await;

    let feed =
        h.db.create_feed(&NewFeed {
            url: "https://poison.example.com/rss".to_string(),
            title: "Poison Feed".to_string(),
            site_url: None,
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

    let ch_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "123456:poison_guard_token".to_string(),
        api_base_url: Some(mock_tg.uri()),
    });
    let ch =
        h.db.create_channel(&NewChannel {
            name: "Poison TG".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: h.master_key.encrypt_json(&ch_cfg).unwrap(),
            credential_group_key: ch_cfg.credential_group_key(),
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
    let dest =
        h.db.create_destination(&NewDestination {
            channel_id: ch.id,
            name: "Poison Chat".to_string(),
            encrypted_config: h
                .master_key
                .encrypt_json(&DestinationConfig::Telegram(TelegramDestinationConfig {
                    chat_id: "-100999".to_string(),
                    message_thread_id: None,
                }))
                .unwrap(),
            enabled: true,
        })
        .await
        .unwrap();
    let route =
        h.db.create_route(&NewRoute {
            name: "Poison Media Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch.id,
            destination_id: dest.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::MediaMode,
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();

    let now = now_unix();
    let make_hls_entry = |slug: &str| NewEntry {
        feed_id: feed.id,
        fingerprint_sha256: sha256_hex(slug.as_bytes()),
        published_at: Some(now - 60),
        discovered_at: now - 30,
        title: Some(format!("HLS Entry {slug}")),
        canonical_url: Some(format!("https://poison.example.com/{slug}")),
        author: None,
        content_html: Some("<p>Body</p>".to_string()),
        first_sentence: Some("Body".to_string()),
        summary_text: Some("Body".to_string()),
        media: vec![MediaAttachment {
            url: format!("https://video.example.com/{slug}/playlist.m3u8"),
            mime_type: Some("application/x-mpegURL".to_string()),
            kind: MediaAttachmentKind::Video,
            length_bytes: None,
            caption: None,
            poster_url: None,
        }],
    };

    // Part A: Per-task catch_unwind converts delivery panics into `retrying` then `dead_letter`.
    let e_panic = match h
        .db
        .insert_entry_if_new(&make_hls_entry("panic-1"))
        .await
        .unwrap()
    {
        feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
        _ => unreachable!(),
    };
    let t_panic =
        h.db.enqueue_delivery_task(route.id, ch.id, dest.id, e_panic.id, now - 10)
            .await
            .unwrap()
            .unwrap();

    assert!(
        h.dispatcher
            .process_next_outbox_task()
            .await
            .expect("panic must be caught without failing outbox worker")
    );
    assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.dispatcher.panic_counts().1, 1);

    let after_first = h.db.get_delivery_task(t_panic.id).await.unwrap().unwrap();
    assert_eq!(after_first.status, DeliveryTaskStatus::Retrying);
    assert_eq!(after_first.attempt_count, 1);
    assert_eq!(
        after_first.diagnostic_log.as_deref(),
        Some("internal panic during delivery")
    );

    // Fast-forward retry delay and verify second panic exhausts `max_delivery_attempts` -> `dead_letter`.
    sqlx::query("UPDATE delivery_tasks SET next_attempt_at = ?1 WHERE id = ?2")
        .bind(now - 5)
        .bind(t_panic.id)
        .execute(h.db.write_pool())
        .await
        .unwrap();

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    assert_eq!(fetch_calls.load(Ordering::SeqCst), 2);
    assert_eq!(h.dispatcher.panic_counts().1, 2);

    let after_second = h.db.get_delivery_task(t_panic.id).await.unwrap().unwrap();
    assert_eq!(after_second.status, DeliveryTaskStatus::DeadLetter);
    assert_eq!(after_second.attempt_count, 2);
    assert_eq!(
        after_second.diagnostic_log.as_deref(),
        Some("internal panic during delivery")
    );

    // Part B: Claim-time circuit breaker stops repeated abnormal abort / OOM restart loops
    // (`attempt_count > max_delivery_attempts` immediately after lease reclaim) WITHOUT invoking any sender.
    let e_abort = match h
        .db
        .insert_entry_if_new(&make_hls_entry("abort-loop"))
        .await
        .unwrap()
    {
        feedcourier::db::models::EntryInsertOutcome::Inserted(e) => *e,
        _ => unreachable!(),
    };
    let t_abort =
        h.db.enqueue_delivery_task(route.id, ch.id, dest.id, e_abort.id, now - 10)
            .await
            .unwrap()
            .unwrap();
    sqlx::query(
        "UPDATE delivery_tasks SET status = 'delivering', attempt_count = 2, lease_until = ?1 WHERE id = ?2",
    )
    .bind(now - 60)
    .bind(t_abort.id)
    .execute(h.db.write_pool())
    .await
    .unwrap();

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    assert_eq!(
        fetch_calls.load(Ordering::SeqCst),
        2,
        "claim-time poison breaker must skip sender invocation completely"
    );
    assert_eq!(h.dispatcher.panic_counts().1, 2);

    let broken = h.db.get_delivery_task(t_abort.id).await.unwrap().unwrap();
    assert_eq!(broken.status, DeliveryTaskStatus::DeadLetter);
    assert_eq!(broken.attempt_count, 3);
    assert!(
        broken
            .diagnostic_log
            .as_deref()
            .unwrap_or_default()
            .contains("crash loop"),
        "expected crash-loop diagnostic, got: {:?}",
        broken.diagnostic_log
    );
}

#[tokio::test]
async fn paused_queue_titleless_entry_reports_unpurged_summary_and_delivers_on_resume_and_rejects_zero_retention()
 {
    // 1. `AppConfig` strictly rejects `RETENTION_HOURS=0` to prevent premature GC races.
    let zero_ret = AppConfig::from_lookup(|k| match k {
        "RETENTION_HOURS" => Some("0".to_string()),
        _ => None,
    });
    assert!(
        zero_ret.is_err(),
        "RETENTION_HOURS=0 must be rejected by AppConfig"
    );

    // 2. End-to-end paused queue with an untitled RSS item (e.g. microblog / social post):
    //    `GET /api/v1/tasks` must report `payload_purged: false` + collapsed `entry_summary`,
    //    must survive GC while queued, and must deliver normally once the queue resumes!
    let feed_server = MockServer::start().await;
    let tg_server = MockServer::start().await;

    let titleless_rss = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Untitled Social Feed</title>
    <link>https://social.example.com</link>
    <description>Posts without title tags</description>
    <item>
      <guid isPermaLink="false">post-no-title-1</guid>
      <link>https://social.example.com/posts/1</link>
      <pubDate>Fri, 16 Aug 2024 15:01:38 GMT</pubDate>
      <description><![CDATA[<p>Fresh microblog update without any RSS title tag.</p>]]></description>
    </item>
  </channel>
</rss>"#;

    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/rss+xml")
                .set_body_string(titleless_rss),
        )
        .mount(&feed_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/botTOK_UNTITLED/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 7701 }
        })))
        .mount(&tg_server)
        .await;

    let h = TestHarness::with_builder(|d| {
        d.with_telegram_sender(
            feedcourier::channels::telegram::TelegramSender::new()
                .with_ssrf_allowlist(&["127.0.0.1/32"])
                .expect("tg allowlist"),
        )
    })
    .await;
    h.dispatcher
        .reload_network_settings(NetSettings {
            outbound_proxy_url: None,
            ssrf_allowlist: vec!["127.0.0.1/32".to_string()],
        })
        .expect("allow loopback");

    let cookie = h.setup_admin_and_cookie().await;

    // Pause outbox queue globally BEFORE polling the feed.
    let (st, _, _) = h
        .send(
            Method::PUT,
            "/api/v1/tasks/queue",
            Some(&cookie),
            Some(json!({ "action": "pause" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let feed =
        h.db.create_feed(&NewFeed {
            url: format!("{}/feed.xml", feed_server.uri()),
            title: "Untitled Social Feed".to_string(),
            site_url: None,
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

    let ch_cfg = ChannelConfig::Telegram(TelegramChannelConfig {
        bot_token: "TOK_UNTITLED".to_string(),
        api_base_url: Some(tg_server.uri()),
    });
    let ch =
        h.db.create_channel(&NewChannel {
            name: "TG Untitled".to_string(),
            kind: ChannelKind::Telegram,
            encrypted_config: h.master_key.encrypt_json(&ch_cfg).unwrap(),
            credential_group_key: ch_cfg.credential_group_key(),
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
    let dest =
        h.db.create_destination(&NewDestination {
            channel_id: ch.id,
            name: "Chat".to_string(),
            encrypted_config: h
                .master_key
                .encrypt_json(&DestinationConfig::Telegram(TelegramDestinationConfig {
                    chat_id: "-100123".to_string(),
                    message_thread_id: None,
                }))
                .unwrap(),
            enabled: true,
        })
        .await
        .unwrap();
    let _route =
        h.db.create_route(&NewRoute {
            name: "Untitled Compact Route".to_string(),
            feed_ids: vec![feed.id],
            match_tags: vec![],
            channel_id: ch.id,
            destination_id: dest.id,
            include_keywords: vec![],
            exclude_keywords: vec![],
            include_regex: None,
            exclude_regex: None,
            options: RouteOptions {
                telegram_mode: TelegramDeliveryMode::CompactCard,
                ..RouteOptions::default()
            },
            enabled: true,
        })
        .await
        .unwrap();

    // Poll feed while queue is paused: entry + queued task commit atomically.
    let poll = h
        .dispatcher
        .ingest()
        .poll_feed(feed.id, false, false)
        .await
        .expect("poll titleless feed");
    assert_eq!(poll.new_entries, 1);
    assert_eq!(poll.enqueued_tasks, 1);

    // Even if maintenance GC runs far into the future (past retention), queued task blocks purge!
    let purged =
        h.db.purge_expired_entry_payloads(now_unix() + 10 * 86_400, 3600)
            .await
            .unwrap();
    assert_eq!(
        purged, 0,
        "queued task while paused must never be purged by GC"
    );

    // Inspect `GET /api/v1/tasks`: must show `entry_title: null`, `payload_purged: false`,
    // AND non-empty `entry_summary` preview!
    let (st, _, raw) = h
        .send(
            Method::GET,
            "/api/v1/tasks?status=queued",
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let tasks = parse_json(&raw);
    let arr = tasks.as_array().expect("tasks array");
    assert_eq!(arr.len(), 1);
    assert!(arr[0]["entry_title"].is_null());
    assert_eq!(
        arr[0]["payload_purged"], false,
        "titleless queued task must NOT report payload_purged=true"
    );
    assert!(
        arr[0]["entry_summary"]
            .as_str()
            .unwrap_or_default()
            .contains("Fresh microblog update without any RSS title tag"),
        "expected summary preview fallback for titleless task, got: {}",
        arr[0]
    );
    let task_id = arr[0]["id"].as_i64().unwrap();

    // Resume queue and process task: must deliver cleanly to Telegram!
    let (st, _, _) = h
        .send(
            Method::PUT,
            "/api/v1/tasks/queue",
            Some(&cookie),
            Some(json!({ "action": "resume" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    assert!(h.dispatcher.process_next_outbox_task().await.unwrap());
    let done = h.db.get_delivery_task(task_id).await.unwrap().unwrap();
    assert_eq!(done.status, DeliveryTaskStatus::Delivered);
    assert_eq!(done.last_status_code, Some(200));
}

#[tokio::test]
async fn concurrent_outbox_workers_bypass_stalled_channel_and_serialize_shared_credential_group() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    // 1. Barrier-controlled local Telegram Bot API mock:
    //    - `/botSLOW_TOKEN/...` notifies `slow_started` and blocks until `release_slow` fires.
    //    - `/botFAST_TOKEN/...` responds immediately with 200 OK.
    //    - `/botSHARED_TOKEN/...` tracks active concurrent requests (asserting max == 1) and
    //      sleeps briefly so any concurrent claim on the same credential group would collide.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}");

    let slow_started = Arc::new(Notify::new());
    let release_slow = Arc::new(Notify::new());
    let shared_in_flight = Arc::new(AtomicUsize::new(0));
    let shared_max_in_flight = Arc::new(AtomicUsize::new(0));
    let shared_completed = Arc::new(AtomicUsize::new(0));

    let srv_slow_started = Arc::clone(&slow_started);
    let srv_release_slow = Arc::clone(&release_slow);
    let srv_shared_in_flight = Arc::clone(&shared_in_flight);
    let srv_shared_max = Arc::clone(&shared_max_in_flight);
    let srv_shared_completed = Arc::clone(&shared_completed);

    let mock_server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let slow_started = Arc::clone(&srv_slow_started);
            let release_slow = Arc::clone(&srv_release_slow);
            let shared_in_flight = Arc::clone(&srv_shared_in_flight);
            let shared_max = Arc::clone(&srv_shared_max);
            let shared_completed = Arc::clone(&srv_shared_completed);

            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);

                if req.contains("/botSLOW_TOKEN/") {
                    slow_started.notify_one();
                    release_slow.notified().await;
                } else if req.contains("/botSHARED_TOKEN/") {
                    let cur = shared_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    shared_max.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    shared_in_flight.fetch_sub(1, Ordering::SeqCst);
                    shared_completed.fetch_add(1, Ordering::SeqCst);
                }

                let body = r#"{"ok":true,"result":{"message_id":42}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });

    let h = TestHarness::with_builder(|d| {
        let mut net = d.http().settings();
        net.ssrf_allowlist = vec!["127.0.0.1".to_string()];
        let http = ProtectedHttpClient::new(net).expect("loopback http");
        let media = Arc::new(ProtectedMediaFetcher::new(http.clone()));
        let tg = feedcourier::channels::telegram::TelegramSender::with_ssrf(
            None,
            media,
            http.ssrf_policy(),
            http.ssrf_dns_resolver(),
        );
        d.with_telegram_sender(tg).with_outbox_concurrency(4)
    })
    .await;

    let now = now_unix();
    let feed =
        h.db.create_feed(&NewFeed::new("https://example.com/concurrent.xml"))
            .await
            .unwrap();

    // Helper to create a Telegram channel + destination + route.
    let create_tg_pipeline = |name: &str, token: &str, chat_id: &str, min_interval_secs: i64| {
        let db = h.db.clone();
        let key = h.master_key.clone();
        let api_base = api_base.clone();
        let name = name.to_string();
        let token = token.to_string();
        let chat_id = chat_id.to_string();
        async move {
            let acct = ChannelConfig::Telegram(TelegramChannelConfig {
                bot_token: token,
                api_base_url: Some(api_base),
            });
            let ch = db
                .create_channel(&NewChannel {
                    name: name.clone(),
                    kind: ChannelKind::Telegram,
                    encrypted_config: key.encrypt_json(&acct).unwrap(),
                    credential_group_key: acct.credential_group_key(),
                    capabilities_json: r#"{"supports_rich_message":true}"#.to_string(),
                    min_interval_secs,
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
                    name: format!("{name} Dest"),
                    encrypted_config: key
                        .encrypt_json(&DestinationConfig::Telegram(TelegramDestinationConfig {
                            chat_id,
                            message_thread_id: None,
                        }))
                        .unwrap(),
                    enabled: true,
                })
                .await
                .unwrap();
            let route = db
                .create_route(&NewRoute {
                    name: format!("{name} Route"),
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
            (ch, dest, route)
        }
    };

    let (ch_slow, dest_slow, route_slow) =
        create_tg_pipeline("Slow A", "SLOW_TOKEN", "-1001", 0).await;
    let (ch_fast, dest_fast, route_fast) =
        create_tg_pipeline("Fast B", "FAST_TOKEN", "-1002", 0).await;

    // Enqueue older slow task first (so serial execution would block Fast B behind Slow A).
    let insert_entry = |slug: &str, ts: i64| {
        let db = h.db.clone();
        let slug = slug.to_string();
        async move {
            match db
                .insert_entry_if_new(&NewEntry {
                    feed_id: feed.id,
                    fingerprint_sha256: sha256_hex(slug.as_bytes()),
                    published_at: Some(ts),
                    discovered_at: ts,
                    title: Some(format!("Title {slug}")),
                    canonical_url: Some(format!("https://example.com/{slug}")),
                    author: None,
                    content_html: Some("<p>Body</p>".to_string()),
                    first_sentence: Some("Body".to_string()),
                    summary_text: Some("Body".to_string()),
                    media: vec![],
                })
                .await
                .unwrap()
            {
                feedcourier::db::models::EntryInsertOutcome::Inserted(e) => e.id,
                _ => panic!("expected new entry"),
            }
        }
    };

    let e_slow = insert_entry("slow-a-1", now - 100).await;
    let e_fast = insert_entry("fast-b-1", now - 50).await;
    let t_slow =
        h.db.enqueue_delivery_task(route_slow.id, ch_slow.id, dest_slow.id, e_slow, now - 10)
            .await
            .unwrap()
            .unwrap();
    let t_fast =
        h.db.enqueue_delivery_task(route_fast.id, ch_fast.id, dest_fast.id, e_fast, now - 10)
            .await
            .unwrap()
            .unwrap();

    // Start bounded concurrent drain in background.
    let dispatcher = h.dispatcher.clone();
    let drain_task = tokio::spawn(async move { dispatcher.drain_due_outbox_tasks(10).await });

    // Wait until Slow A is actively stalled inside its HTTP request.
    tokio::time::timeout(Duration::from_secs(3), slow_started.notified())
        .await
        .expect("Slow A must be claimed and reach mock server");

    // Fast B MUST complete BEFORE Slow A is released (proving non-blocking concurrency).
    let mut fast_done = false;
    for _ in 0..40 {
        let cur_fast = h.db.get_delivery_task(t_fast.id).await.unwrap().unwrap();
        if cur_fast.status == DeliveryTaskStatus::Delivered {
            fast_done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        fast_done,
        "Fast B must finish while Slow A is still stalled on a different credential group"
    );
    let slow_mid = h.db.get_delivery_task(t_slow.id).await.unwrap().unwrap();
    assert_eq!(
        slow_mid.status,
        DeliveryTaskStatus::Delivering,
        "Slow A must still be Delivering when Fast B finishes"
    );

    // Release Slow A and confirm the drain completes cleanly.
    release_slow.notify_one();
    let drained = tokio::time::timeout(Duration::from_secs(3), drain_task)
        .await
        .expect("drain finishes promptly after release")
        .unwrap()
        .unwrap();
    assert_eq!(drained, 2);
    assert_eq!(
        h.db.get_delivery_task(t_slow.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        DeliveryTaskStatus::Delivered
    );

    // 2. Credential-group serialization + prompt re-scan + pacing preservation:
    //    Two channels sharing `SHARED_TOKEN` (same `credential_group_key`).
    //    Part A (`min_interval_secs = 0`): both tasks finish in one drain, never in parallel (`max == 1`).
    let (ch_sh1, dest_sh1, route_sh1) =
        create_tg_pipeline("Shared 1", "SHARED_TOKEN", "-2001", 0).await;
    let (ch_sh2, dest_sh2, route_sh2) =
        create_tg_pipeline("Shared 2", "SHARED_TOKEN", "-2002", 0).await;
    assert_eq!(ch_sh1.credential_group_key, ch_sh2.credential_group_key);

    let e_sh1 = insert_entry("shared-1", now - 30).await;
    let e_sh2 = insert_entry("shared-2", now - 20).await;
    let t_sh1 =
        h.db.enqueue_delivery_task(route_sh1.id, ch_sh1.id, dest_sh1.id, e_sh1, now - 5)
            .await
            .unwrap()
            .unwrap();
    let t_sh2 =
        h.db.enqueue_delivery_task(route_sh2.id, ch_sh2.id, dest_sh2.id, e_sh2, now - 5)
            .await
            .unwrap()
            .unwrap();

    let shared_drained = h.dispatcher.drain_due_outbox_tasks(10).await.unwrap();
    assert_eq!(shared_drained, 2);
    assert_eq!(
        shared_max_in_flight.load(Ordering::SeqCst),
        1,
        "tasks sharing one credential_group_key must NEVER execute concurrently"
    );
    assert_eq!(shared_completed.load(Ordering::SeqCst), 2);
    assert_eq!(
        h.db.get_delivery_task(t_sh1.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        DeliveryTaskStatus::Delivered
    );
    assert_eq!(
        h.db.get_delivery_task(t_sh2.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        DeliveryTaskStatus::Delivered
    );

    //    Part B (`min_interval_secs = 60`): after task 3 delivers and updates pacing_next_allowed_at,
    //    task 4 on the same credential group is re-claimed only after task 3 completes and is
    //    cleanly Deferred by pacing rather than racing ahead.
    let (ch_p1, dest_p1, route_p1) =
        create_tg_pipeline("Paced 1", "PACED_TOKEN", "-3001", 60).await;
    let (ch_p2, dest_p2, route_p2) =
        create_tg_pipeline("Paced 2", "PACED_TOKEN", "-3002", 60).await;
    assert_eq!(ch_p1.credential_group_key, ch_p2.credential_group_key);

    let e_p1 = insert_entry("paced-1", now - 15).await;
    let e_p2 = insert_entry("paced-2", now - 10).await;
    let t_p1 =
        h.db.enqueue_delivery_task(route_p1.id, ch_p1.id, dest_p1.id, e_p1, now - 5)
            .await
            .unwrap()
            .unwrap();
    let t_p2 =
        h.db.enqueue_delivery_task(route_p2.id, ch_p2.id, dest_p2.id, e_p2, now - 5)
            .await
            .unwrap()
            .unwrap();

    let paced_drained = h.dispatcher.drain_due_outbox_tasks(10).await.unwrap();
    assert_eq!(paced_drained, 2);
    assert_eq!(
        h.db.get_delivery_task(t_p1.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        DeliveryTaskStatus::Delivered
    );
    let p2_after = h.db.get_delivery_task(t_p2.id).await.unwrap().unwrap();
    assert_eq!(
        p2_after.status,
        DeliveryTaskStatus::Deferred,
        "second task on paced credential group must be deferred after first updates pacing"
    );
    assert!(p2_after.next_attempt_at > now);

    mock_server.abort();
}
