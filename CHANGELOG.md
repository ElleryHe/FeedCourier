# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.8] - 2027-01-01

### Added

- **JS Plugin Host API v1.1 (`min_core: 0.3.8`, `api_version: "1"`) & Official Bluesky Channel Support (`migrations/0007_plugin_account_state.sql`, `src/plugins/`, `src/channels/image_transcode.rs`, `src/api/handlers.rs`, `web/src/views/ChannelsView.tsx`, `docs/{,zh/}plugins/`)**:
  - Added encrypted, per-channel persistent plugin state (`fc.accountState.get` / `set` / `delete` backed by migration `0007_plugin_account_state.sql`) so JS plugins reuse and refresh long-lived sessions (such as Bluesky AT Protocol JWTs) across deliveries without re-logging in on every post.
  - Added SSRF-safe image upload preparation (`fc.fetchImageForUpload`, automatically transcoding/downscaling images to fit caller byte budgets), `fc.fetch({ bodyBase64 })` for binary uploads, Unicode grapheme utilities (`fc.graphemeLength`, `fc.truncateGraphemes`), `cooldown_credential_group` on `RateLimited` results, and `manifest.capabilities.default_rate_limit` auto-prefill in the WebUI channel modal.
  - Synchronized the embedded `src/plugins/market_snapshot.json` and bilingual plugin documentation with the official **Bluesky** single-file JS channel plugin (`0.3.8` in `FeedCourier-Plugins`) supporting `@atproto/api` RichText facets, JWT session reuse/refresh, native image blob uploads, and AT Protocol pacing defaults (`1,500/hr`, `10,500/day`).
- **Telegram `MediaMode` Strict Pure-Media Delivery (`src/channels/telegram.rs`, `web/src/views/{RoutesView,FeedsView}.tsx`, `web/src/i18n/`, `src/mcp/tools.rs`, `docs/{,zh/}channels/telegram.md`)**:
  - Disabling `show_read_original` on a Telegram `MediaMode` route now delivers strictly pure media with no captions, author names, summary snippets, or jump links; zero-media entries are silently skipped and degraded text-link fallbacks are suppressed.
  - Clarified WebUI route and feed-preview toggles with explicit pure-media wording and inline status callouts in English and Simplified Chinese.
- **Dual-Branch Governance, CI Frontend Verification & Automated Portal Release Sync (`.github/workflows/`, `.github/dependabot.yml`, `CONTRIBUTING.md`, `web/package.json`)**:
  - Added `main-pr-guard.yml` (`Allow only develop -> main PRs`) and `sync-main-to-develop.yml` to enforce persistent `develop → main` promotion with automated post-release back-merges, and retargeted Dependabot PRs to `develop` with patch-only Cargo grouping.
  - Wired real TypeScript project-reference checking (`pnpm --dir web run typecheck` / `tsc -b --noEmit`), Node frontend regression tests (`pnpm --dir web test`), and Vite bundle-split verification (`pnpm --dir web run verify:bundle`) into both CI and Release workflows, and added automated `feedcourier-site` portal release dispatch to `release.yml`.

### Changed

- **Backend, Storage & Engine Performance Overhaul (`src/api/`, `src/db/repo.rs`, `src/crypto.rs`, `src/logging/layer.rs`, `src/ingest/`, `src/plugins/js_runtime.rs`, `src/channels/{hls,telegram}.rs`)**:
  - Added `tower-http` gzip/brotli `CompressionLayer` for REST API payloads and embedded SPA assets (`src/api/mod.rs`).
  - Eliminated N+1 SQLite queries across WebUI list endpoints (`feeds`, `channels`, `routes`, `plugins`) with constant query counts (`tests/webui_list_query_counts.rs`) and replaced `Overview` full entry scans with indexed scalar subqueries (`src/db/repo.rs`).
  - Moved SHA-256 fingerprint deduplication ahead of `ammonia` HTML sanitization and offloaded `ammonia` sanitization, `Argon2id` password hashing/verification (4-permit semaphore), and pure-Rust HLS CMAF/MPEG-TS remuxing (1-permit semaphore) onto `tokio::task::spawn_blocking` to keep Tokio async workers responsive.
  - Introduced a warm pooled `JsWorkerPool` for Boa JS plugins that releases CPU semaphore permits across async `fc.fetch` I/O, added 4-way bounded concurrency to Readability full-text prefetching and HLS segment downloads, and cached proxied `reqwest::Client` instances in `TelegramSender` and `DefaultMediaStreamFetcher` for TCP keep-alive reuse while preserving SSRF checks.
  - Implemented `register_callsite`, `enabled`, `max_level_hint`, and `EnvFilter` span lifecycle forwarding on `RedactingLayer` (`src/logging/layer.rs`) to short-circuit disabled third-party `trace!`/`debug!` spans and events before allocation or regex redaction.
- **WebUI Code Splitting, Vendor Chunking, Rendering Speed & Async Recovery (`web/vite.config.ts`, `web/src/`, `web/scripts/verify-bundle-split.mjs`, `web/tests/`)**:
  - Lazy-loaded all 8 views and active EN/ZH locale catalogs on demand and configured Vite 8 Rolldown `codeSplitting.groups` (`vendor-react`, `vendor-query`, `vendor-icons`), consolidating 24 `lucide-react` micro-chunks and shrinking the initial entry script by **89.2%** (`776.42 kB → 83.83 kB` raw, `24.24 kB` gzip; 17 total JS chunks).
  - Refactored `TasksView` to mount a single responsive DOM tree (`useMediaQuery`), memoized `Set`-based bulk selection, and cached `Intl.DateTimeFormat` instances (~`50–60x` faster 250-task selection and formatting benchmark).
  - Added bilingual cold-start loading and recovery cards with explicit Reload actions, locale-switch loading indicators and failure toasts, cross-browser stale chunk-error detection in `ErrorBoundary` promoting page reload, and per-view scoped lazy retries.

### Fixed

- **WebUI Channel Account Quota Isolation (`web/src/views/ChannelsView.tsx`)**: Prevented plugin `default_rate_limit` prefill values from leaking into built-in channel forms when switching channel types.
- **Documentation SEO, Headers, Contrast & Bilingual Parity (`docs/`)**: Hardened Cloudflare Pages `_headers`, fixed nested canonical trailing slashes, unified Schema.org JSON-LD with portal backlinks, upgraded WCAG AA contrast tokens, pointed VitePress `editLink` targets to `develop`, and added `docs/DESIGN.md`.

## [0.3.7] - 2026-12-30

### Added

- **Contextual First-Run Onboarding & Cross-View Prerequisite Links (`web/src/App.tsx`, `OverviewView.tsx`, `FeedsView.tsx`, `ChannelsView.tsx`, `RoutesView.tsx`, `web/src/i18n/`)**:
  - Added a 3-step Getting Started checklist (`Feeds → Channels → Routes`) on `OverviewView` while initial setup is incomplete, collapsing all-zero telemetry and maintenance panels behind an expandable toggle and surfacing an explicit unconfigured-channels state on the Active Channel Cooldowns card.
  - Replaced dead-end prerequisite notices across `RoutesView`, `RouteEditorModal`, `FeedPreviewModal`, and SMTP `PUBLIC_URL` banners with direct cross-view navigation actions in both English and Simplified Chinese.
- **WebUI Fault Tolerance & One-Time Secret Guards (`web/src/components/ui/ErrorBoundary.tsx`, `primitives.tsx`, `AccountSecurityCard.tsx`, `SettingsView.tsx`, `main.tsx`)**:
  - Added `root` and per-section React `ErrorBoundary` components, unified `QueryErrorState` retry banners with error-safe `—` metric fallbacks, and a network-settings save guard when initial settings fail to load.
  - Hardened one-time secret modals (MCP bearer tokens and 2FA recovery codes) with `dismissible={false}` and explicit acknowledgment checkboxes to prevent accidental Escape/backdrop dismissal.
- **Repository Governance & WebUI Design Baseline (`.github/workflows/ci.yml`, `.github/workflows/release.yml`, `.github/CODEOWNERS`, `DESIGN.md`)**:
  - Added the **`CI Gate`** status-check aggregator job in `.github/workflows/ci.yml`, added `.github/CODEOWNERS`, bound release publishing jobs to the `release` GitHub Environment, and added `DESIGN.md` documenting the FeedCourier WebUI design system tokens.

### Changed

- **Bounded Concurrent Outbox Workers with Credential-Group Exclusion (`src/db/repo.rs`, `src/scheduler/mod.rs`, `tests/scheduler_api.rs`, `tests/net_ingest.rs`)**:
  - Updated `Database::claim_next_delivery_task` to atomically skip candidates whose channel `credential_group_key` already holds an active, non-expired `delivering` lease while preserving oldest-first dispatch and crash recovery.
  - Replaced the serial outbox loop with a bounded `Semaphore` + `JoinSet` worker pool (`DEFAULT_OUTBOX_CONCURRENCY = 4`, configurable via `DeliveryDispatcher::with_outbox_concurrency`), eliminating cross-channel head-of-line blocking when one destination stalls or rate-limits.
- **SQLite Outbox Index & Candidate-Only Fingerprint Deduplication (`migrations/0006_delivery_tasks_status_id_index.sql`, `src/ingest/mod.rs`, `tests/db_crypto.rs`)**:
  - Added composite index `idx_delivery_tasks_status_id (status, id DESC)` on `delivery_tasks` for fast status-filtered Outbox listing.
  - Updated `load_existing_fingerprints` / `poll_feed` to query only deduplicated candidate SHA-256 hashes in bounded SQLite `IN` chunks using the covering `(feed_id, fingerprint_sha256)` index instead of loading full feed history on every poll.
- **Build Toolchain & Dependency Upgrades (`Dockerfile`, `web/`, `docs/`)**:
  - Upgraded the container Node builder (`node:24-alpine → node:26-alpine`), WebUI dependencies (`@tanstack/react-query`, `lucide-react`, `typescript`, `vite`, `@vitejs/plugin-react`, `@types/node`, `@types/react`), Docs toolchain (`vue`, `wrangler`), and pinned `docs/package.json` `packageManager` to `pnpm@10.34.10` for Cloudflare Workers Builds.

### Security

- **RustSec Advisories Audit & Patching (`Cargo.lock`, `deny.toml`, `.github/workflows/ci.yml`, `.github/workflows/release.yml`)**:
  - Enabled `advisories` in the CI `cargo-deny` job (`cargo deny check advisories licenses bans sources`) and patched **10 RustSec vulnerability advisories** via SemVer-compatible upgrades: `ammonia` (`4.2.5 → 4.2.8`, `RUSTSEC-2026-0716`), `html2text` (`0.17.4 → 0.17.5`, `RUSTSEC-2026-0736`), `lettre` (`0.11.25 → 0.11.27`, `RUSTSEC-2026-0665`–`0669`), and `serde_json` (`1.0.154 → 1.0.157`, `RUSTSEC-2026-0649`/`0650`/`0659`), with narrowly scoped `deny.toml` ignores for upstream-blocked `RUSTSEC-2026-0459` (`libsqlite3-sys 0.37.0` via `sqlx-sqlite 0.9.1`) and `unmaintained` informational advisories (`RUSTSEC-2026-0543`/`0555`).
  - Restricted `.github/workflows/release.yml` default permissions to `contents: read`, scoping `contents: write` strictly to the final `release` job.

## [0.3.6] - 2026-12-27

### Security

- **Resolve All 13 Dependabot Alerts in Documentation Toolchain (`docs/pnpm-workspace.yaml`, `docs/pnpm-lock.yaml`, `.github/dependabot.yml`)**:
  - Added targeted `pnpm` overrides in `docs/pnpm-workspace.yaml` (`vite@^6.4.6`, `dompurify@^3.5.0`, `katex@^0.19.0`) and refreshed `docs/pnpm-lock.yaml`, upgrading transitive `vite` (`5.4.21 → 6.4.6`, also upgrading `esbuild` from `0.21.5` to `0.25.12`), `dompurify` (`3.4.17 → 3.5.2`), and `katex` (`0.16.47 → 0.19.2`) while preserving stable `vitepress@1.6.4` and `mermaid@11`, bringing `pnpm audit` to **0 vulnerabilities** across both `docs/` and `web/`.
  - Added a Dependabot ignore rule for `mermaid >= 12.0.0` in `.github/dependabot.yml` while `vitepress-plugin-mermaid@2.0.17` requires `mermaid` `10 || 11`.

### Documentation

- **Third-Party Docker Image Clarification (`docs/guide/advanced-deployment.md`, `docs/zh/guide/advanced-deployment.md`)**:
  - Explicitly documented that `aiogram/telegram-bot-api:latest` in Pattern 1 is a community/third-party Docker build compiled from the official open-source `tdlib/telegram-bot-api` server (not an official Telegram-published container image), and noted that security-sensitive deployments can build directly from `tdlib/telegram-bot-api` source.

## [0.3.5] - 2026-12-21

### Added

- **Telegram `MediaMode` Reply-to-Root Multi-Message Grouping (`src/channels/telegram.rs`)**:
  - When a single entry splits across multiple Telegram messages—due to `> 10` media items, incompatible media-group buckets (`Photo/Video` vs. `Document` vs. `Audio`), multipart payload splits, degraded text batches, or overflow degraded-link messages—Message #1 sends normally with the concise caption and **every subsequent message automatically replies to Message #1** via `reply_parameters: { "message_id": root_msg_id, "allow_sending_without_reply": true }`.
  - Follow-up photo albums remain clean and captionless while preserving native Telegram reply threading across `429` rate-limit and crash checkpoint resumptions (`DeliveryCheckpoint::Telegram.sent_message_ids[0]`).
- **Automatic Local Bot API (`--local`, `2000 MiB`) Detection & `O(1)`-RAM Hybrid Disk-Spool Streaming (`src/channels/media_spool.rs`, `src/channels/telegram.rs`, `src/channels/image_transcode.rs`, `src/net/mod.rs`, `src/scheduler/mod.rs`, `src/main.rs`, `web/src/views/ChannelsView.tsx`)**:
  - Added zero-side-effect automatic `--local` capability probing (`POST /setChatPhoto` with `chat_id = 0` and `file:///...`) for custom `api_base_url` channels (with lazy one-shot auto-upgrade for legacy `<= v0.3.4` custom-URL channels), distinguishing true `telegram-bot-api --local` (`2000 MiB`) instances from `50 MiB` reverse proxies and surfacing a **`Local Bot API (2000 MiB)`** badge on WebUI Telegram channel cards.
  - Added hybrid memory/disk streaming (`MediaPayload` + RAII `TempSpoolFile` under `{DATA_DIR}/tmp_media/` with `0600` permissions, `4 GiB` global spool budget, automatic cleanup on `Drop` and startup): attachments `<= 16 MiB` stay purely in RAM while larger media (`> 16 MiB`, up to `2000 MiB` on `--local`) stream directly to/from disk in `64 KiB` chunks with seek-based MP4 `moov` metadata extraction (skipping multi-GB `mdat` boxes), adaptive transfer/upload timeouts (`180s`–`3600s`), and `30s` outbox lease heartbeats.
  - Under detected `--local` channels, lifted the static-artwork image source fetch ceiling from `50 MiB` to **`200 MiB`** (continuing to downscale `ratio <= 20:1` images into `<= 10 MiB` JPEG `Photo`s to preserve Telegram's 9-grid visual preview), lifted `sendMediaGroup` multipart batch splitting from `45 MiB` to **`1950 MiB`**, lifted pure-Rust `.m3u8` HLS remuxing from `50 MiB` to **`200 MiB`**, and lifted `> 20:1` strips, `> 10 MiB` animations, and `> 200 MiB` original files to streaming lossless `Document` uploads up to **`2000 MiB`**.
- **Bilingual "Advanced Deployment" Documentation (`docs/guide/advanced-deployment.md`, `docs/zh/guide/advanced-deployment.md`)**:
  - Added the new **Advanced Deployment** / **进阶部署** guide right after Quick Start featuring **Pattern 1: Sidecar Local Telegram Bot API Server (`2000 MiB` Large-Media Delivery)** with complete `docker-compose.yml` (`SSRF_ALLOWLIST: "telegram-bot-api"`), `my.telegram.org` setup steps, WebUI capability verification, and troubleshooting.

## [0.3.4] - 2026-12-08

### Fixed

- **Accurate Outbox `payload_purged` Reporting, Untitled Entry Previews & Atomic Ingest/Enqueue (`src/db/`, `src/ingest/mod.rs`, `src/config.rs`, `src/api/dto.rs`, `src/mcp/tools.rs`, `web/src/views/TasksView.tsx`)**:
  - Exposed explicit `payload_purged: bool` (`e.payload_purged_at IS NOT NULL`) and a short collapsed `entry_summary` preview snippet across `GET /api/v1/tasks` (`DeliveryTaskDto`) and MCP `inspect_failed_deliveries` (with `<untrusted_feed_content field="entry_summary">` framing), eliminating the false-positive *"Entry #xxxx (payload cleaned up)"* label and disabled retry button previously shown on queued or ignored titleless RSS items (e.g. social/microblog or image-only feeds whose metadata was completely intact).
  - Combined per-entry `entries` insertion and matching `delivery_tasks` enqueueing (or `silent_init` immediate purge) into a single atomic SQLite write transaction (`Database::insert_entry_and_enqueue_tasks`) using a fresh post-Readability `discovered_at` timestamp, and enforced `RETENTION_HOURS >= 1` in `AppConfig`, eliminating any theoretical GC race window between ingestion and task creation.

### Changed

- **Telegram `MediaMode` Large & Multi-Image Reliability Overhaul (`src/channels/telegram.rs`, `src/channels/image_transcode.rs`, `src/net/mod.rs`, `src/scheduler/mod.rs`)**:
  - Replaced the fixed `30s` total wall-clock media download timeout with a **`30s` per-chunk idle read timeout** and **`180s` total transfer ceiling** (`OutboundRequest::idle_read_timeout`), per-host stream serialization (`1` active download per origin host to prevent per-IP multi-connection throttling on proxies like `i.pixiv.re`, while still fetching up to `3` distinct hosts concurrently per batch and `4` globally) preserving original album order, automatic per-item mid-flight outbox lease renewal, and `1` automatic in-place retry on transient errors.
  - Added **Smart URL-First + 6-Hour Per-Host Negative Bypass Cache**: keeps zero-bandwidth Telegram URL delivery for fast public image hosts while skipping URL mode immediately for images declaring `> 5 MiB` or hosts that previously failed Telegram's remote fetcher (such as slow/anti-hotlink reverse proxies like `i.pixiv.re`).
  - Distinguished **transient** media fetch failures (timeouts, `408`/`425`/`429`/`5xx`, connection resets) from **permanent** errors (`404`/`403`, SSRF, `> 50 MiB`): transient batch failures now return `DeliveryOutcome::Retry` so the full album delivers intact once origin caches warm instead of silently sending 1 photo + broken text links; only permanent failures or the final delivery attempt degrade individual items to links and emit `[warn]` diagnostics (`Delivered (Warn)`).
  - Added an OOM-bounded pure-Rust image inspection & JPEG transcoding pipeline (`src/channels/image_transcode.rs`, `1`-permit semaphore, `image::Limits` `16384px` / `256 MiB`, white alpha compositing): static images between `10 MiB` and `50 MiB` or exceeding Telegram's `width + height <= 10,000` photo cap (with aspect ratio `<= 20:1`) are downscaled/transcoded in memory to high-quality JPEG (`<= 10 MiB`) so they stay inline inside `Photo` albums; extreme-aspect-ratio strips (`> 20:1`) and animated images `> 10 MiB` are promoted to lossless `Document` uploads (`<= 50 MiB`).
  - Split large multipart `sendMediaGroup` batches at `<= 45 MiB` combined payload per HTTP POST and raised multipart upload timeout to `180s` across `MediaMode` and `RichMessage` video attachments.
- **Telegram `RichMessage` Heading Size Step-Down (`src/channels/telegram.rs`)**:
  - Uniformly stepped down all Telegram `RichMessage` heading sizes by one level for calmer mobile and desktop typography: article titles now render as plain-foreground `<h4>` (`Block::Heading { level: 4 }`), body headings use `ParseOptions.heading_offset = 4` (`h1→h5`, `h2+→h6`), and channel connectivity test rich messages (`send_test`) use `<h3>`.

## [0.3.3] - 2026-12-07

### Added

- **Dead-Letter Lifecycle Management & RSS Metadata Inspector (`migrations/0005_dead_letter_management.sql`, `src/db/`, `src/api/`, `src/scheduler/mod.rs`, `src/mcp/tools.rs`, `web/src/views/TasksView.tsx`)**:
  - Added `ignored` delivery task status (`POST /api/v1/tasks/ignore`) and permanent task deletion (`POST /api/v1/tasks/delete`) supporting single, multi-selected batch, and all-dead-letter cleanup (with optional `include_ignored`), while preserving `delivery_tasks` autoincrement watermarks (`sqlite_sequence`), capturing an automatic `pre-v0.3.3-backup.db` snapshot before applying migration `0005`, and keeping permanent `entries.fingerprint_sha256` rows intact so deleted tasks are never re-ingested on future polls.
  - Protected unresolved `dead_letter` tasks from premature entry payload garbage collection (`purge_expired_entry_payloads`), preserving RSS entry titles, links, HTML, and media attachments past `RETENTION_HOURS` until the task is retried, ignored, or deleted, and hardened the outbox dispatcher with per-task panic isolation and a claim-time poison-task breaker (`attempt_count > max_delivery_attempts`) to prevent restart crash loops.
  - Added `GET /api/v1/tasks/{id}/entry` and the WebUI Task Inspector **RSS Entry Metadata** panel showing the article title, original URL, feed title/XML URL, author (`dc:creator`), published/discovered timestamps, SHA-256 fingerprint, extracted media attachments (with poster URLs), and read-only Summary / Sanitized HTML preview.
  - Added MCP tools `get_task_entry` (`readonly` + `admin`, wrapping all untrusted entry metadata and `media[].caption` in `<untrusted_feed_content>` boundaries alongside strict RFC 6838 MIME and `http(s)` URL filtering) and `resolve_failed_deliveries` (`admin`, supporting `action = "retry" | "ignore" | "delete"`), and extended `inspect_failed_deliveries` to filter `"ignored"` tasks.
- **Pure-Rust SSRF-Safe Telegram `.m3u8` (HLS) Video Remux & Upload (`src/channels/hls.rs`, `src/channels/telegram.rs`, `src/ingest/html.rs`)**:
  - Added zero-dependency, zero-`unsafe` VOD HLS (`.m3u8`) playlist fetching and lossless Faststart ISO-BMFF (`.mp4`) remuxing supporting both MPEG-TS (`.ts` H.264 + ADTS AAC, such as Bluesky video feeds) and CMAF / fMP4 (`#EXT-X-MAP` + `.m4s`) streams — **zero `ffmpeg` dependency**, enforcing strict parser bounds (global `400,000`-sample cap across tracks, checked box/offset/SPS arithmetic, bounded dimensions, and capped master-variant fallback attempts), `ProtectedHttpClient` SSRF guards, per-channel proxy settings, smart 50 MiB bitrate variant step-down, and `<video poster="...">` cover thumbnail extraction (`MediaAttachment.poster_url`).
  - Integrated native HLS-to-MP4 uploads into both Telegram **`RichMessage`** (`tg://video?id=...` multipart attachment) and **`MediaMode`** (`sendVideo` / `sendMediaGroup`), with graceful fallback to poster photo + link for live streams (without `#EXT-X-ENDLIST`), encrypted streams, or >50 MiB videos.
- **Telegram Route Option `show_read_original` (`src/channels/mod.rs`, `src/channels/telegram.rs`, `src/mcp/tools.rs`, `web/src/views/RoutesView.tsx`, `web/src/views/FeedsView.tsx`)**:
  - Added per-route `RouteOptions.show_read_original` (default `true`, exposed in WebUI Route Editor, Feed Preview Debug Push, REST API, and MCP `configure_route` / `test_push_feed_entry`): disabling it hides the bottom `"Read original"` / `"阅读原文"` link button in `RichMessage` & `CompactCard` (updating truncation notices cleanly) and omits the trailing `"Link"` / `"链接"` line in `MediaMode`, keeping article titles clean foreground text.

### Changed

- **Telegram Compact Card (`compact_card`) Layout Redesign (`src/channels/telegram.rs`, `src/ingest/html.rs`)**:
  - Removed the cramped outer `<blockquote>` / `<blockquote expandable>` wrapper in favor of clean direct editorial formatting: bold title, natural paragraph spacing (`\n\n`) and `• ` bullet list items (`<= 500` UTF-16 units with clean sentence/word-boundary truncation and auto-entity suppression), and bottom italic `Source · Author · Time` metadata.
  - Preserved paragraph breaks in `extract_summary_text`, stripped `<video>`/`<audio>` fallback boilerplate (e.g., `"Your browser does not support HTML5 video playback."`) from `html_to_plain_text` and digest extraction, and added automatic title / leading-title-prefix deduplication so social microblog posts (Bluesky, Mastodon, etc.) no longer repeat their title in the body.
- **Rust Dependency Upgrades (`Cargo.toml`, `Cargo.lock`)**:
  - Upgraded 12 Rust crates (`http 1.6.0`, `bytes 1.12.2`, `sqlx 0.9.1`, `hickory-resolver 0.26.4`, `url 2.5.9`, `ipnet 2.12.3`, `html-escape 0.3.1`, `htmd 0.7.0`, `sha2 0.11.3`, `qrcode 0.15.0`, `rmcp 3.12.1`, and `anyhow 1.0.105`).

## [0.3.2] - 2026-12-06

### Changed

- **Feed Parser & Rust Dependency Upgrades (`Cargo.toml`, `src/ingest/mod.rs`)**:
  - Upgraded `feed-rs` (`3.0 -> 3.1.0`, adapting entry timestamp extraction to `dt.timestamp().as_second()` for `jiff` so both locked and fresh source builds compile cleanly), `dom_smoothie` (`0.19 -> 0.20.0`), `htmd` (`0.5 -> 0.6.1`), `lettre` (`0.11.25`), and `rand` (`0.10.4`).
- **WebUI & Documentation Dependency Upgrades (`web/package.json`, `docs/package.json`)**:
  - Upgraded WebUI dependencies (`vite` `8.4.1`, `lucide-react` `1.88.0`, `@tanstack/react-query` `5.108.5`, `tailwind-merge` `3.7.3`, `@types/react` `19.3.3`) and documentation toolchain (`vue` `3.5.47`, `wrangler` `4.171.0`).
- **MCP Client Setup (`web/src/views/SettingsView.tsx`, `docs/mcp/setup.md`, `docs/zh/mcp/setup.md`)**:
  - Updated the WebUI MCP token modal and bilingual MCP documentation for **Grok Build** (formerly Cursor), generating native `~/.grok/config.toml` (`[mcp_servers.feedcourier]`) TOML snippets and `grok mcp add --transport http` commands while retaining generic Streamable HTTP `.mcp.json` / `.cursor/mcp.json` compatibility.
- **Documentation Site Name SEO & Maintenance Automation (`docs/.vitepress/config.mts`, `.github/dependabot.yml`)**:
  - Added Schema.org `WebSite` structured data (`@graph` alongside `SoftwareApplication`), `<meta name="application-name" content="FeedCourier">`, and PNG/Apple Touch icon links on the documentation homepage so search engines consistently display **FeedCourier** as the site name for `feedcourier.ellery.me`.
  - Grouped monthly Dependabot version updates per ecosystem (`cargo`, `web`, `docs`, `github-actions`) to prevent lockfile merge conflicts across concurrent bot PRs.

## [0.3.1] - 2026-11-25

### Added

- **In-Process JS Plugin Engine (`boa_engine`) & One-Click WebUI Plugin Center (`migrations/0004_js_plugins.sql`, `src/plugins/`, `ElleryHe/FeedCourier-Plugins`)**:
  - Embedded a pure-Rust JavaScript sandbox (`boa_engine`) running single-file ES module `plugin.js` plugins (`runtime: "js"`, Plugin API v1) directly inside the FeedCourier binary — **zero Docker Compose sidecars, zero extra ports, and zero external runtimes** — supporting custom delivery channels (`kind: "channel"`, `ChannelKind::Plugin`), delivery-time render processors (`kind: "processor"`, `onRender`), and post-delivery callbacks (`onDelivered`).
  - Exposed a hardened `globalThis.fc` host API (`fc.fetch`, `fc.sha256`, `fc.hmacSha256`, `fc.md5`, `fc.base64Encode`, `fc.base64Decode`, `fc.base64UrlEncode`, `fc.utf8ByteLength`, `fc.truncateUtf8Bytes`, `fc.htmlToText`, `fc.unixNow`, `fc.uuid`) with zero filesystem/shell/env access. `fc.fetch` enforces a strict dual allowlist: cloud metadata literal IPs (`169.254.169.254`, `169.254.170.2`, `100.100.100.200`, `fd00:ec2::254`, including IPv4-mapped IPv6/NAT64 forms), metadata hostnames (`metadata.google.internal`, `metadata.goog`, `instance-data`), unspecified addresses (`0.0.0.0`, `::`), and HTTP 3xx redirects are unconditionally blocked across direct and proxied calls (direct and local-DNS `socks5://` connections also validate resolved DNS IPs, while remote-DNS `http://`/`https://`/`socks5h://` proxies enforce client-side hostname & literal-IP checks); only non-empty `format: "uri"` origins explicitly submitted by an administrator enter the private/LAN `admin_uri_origins` allowlist (schema `default` values on `format: "uri"` are only auto-filled/pre-filled when their host is a public domain declared in `meta.allowed_hosts` and stay on the public SSRF path without private-origin bypass; `validate()` `normalized_config` cannot introduce or alter `format: "uri"` origins); plugin-declared `meta.allowed_hosts` route through `ProtectedHttpClient` with connect-time DNS SSRF protection and fail-closed `use_proxy` support on `ChannelKind::Plugin` accounts. Enforced a global concurrency cap of **4** simultaneous JS executions, per-hook wall-clock deadlines with cancellation checked at every `fc.*` host call (clamping `fc.fetch` timeouts to remaining hook budget), and a **3-consecutive-timeout automatic circuit breaker** counting only genuine hook deadline overruns (never slot-wait or shorter per-request `fc.fetch` `timeoutMs` expirations; `plugins.disabled_reason` surfaced as an **Auto-disabled** alert banner in the WebUI). HTML returned by `onRender` is always re-sanitized through `ammonia`, and `deliver` checkpoints are capped at `16 KiB`.
  - Added persistent, at-least-once `on_delivered` event dispatch (`plugin_events` table committed atomically inside the task delivery transaction, dispatched by a dedicated background worker with exponential backoff up to 5 attempts).
  - Added one-click Marketplace installation & version upgrades (`POST /api/v1/plugins/install` with `dry_run` preview, SHA-256 checksum verification, `allowed_hosts` security badges, version changelogs, and `409 Conflict` / `replace_custom` overwrite protection for custom-uploaded plugins), custom single-file `.js` upload (`POST /api/v1/plugins/upload`), source inspection (`GET /api/v1/plugins/{id}/source`), and safe uninstall (`DELETE /api/v1/plugins/{id}` with `409 Conflict` + `?cascade=true` reference guard) alongside full `ChannelKind::Plugin` support and typed schema-driven route/account/destination forms (`SchemaFormFields`).
  - Published the official **`ntfy`** and **`Bark`** (Telegram Compact Card-style summary layout with UTF-8 byte-budget truncation) single-file JS channel plugins in `ElleryHe/FeedCourier-Plugins` with automated `node --test` CI checks and SHA-256 versioned index generation.
- **Unified Redacting Structured Logging & Isolated Log Storage (`src/logging/`, `src/config.rs`)**:
  - Added a unified single-pass redacting `tracing` layer driving both `stdout` (`LOG_FORMAT=text|json`) and bounded non-blocking async log storage (isolated `<DATA_DIR>/logs.db` SQLite WAL database by default with 7-day / 100k-row retention, or optional ClickHouse HTTP `JSONEachRow` backend via `LOG_STORE=clickhouse` & `LOG_CLICKHOUSE_*` formatting `DateTime64(3, 'UTC')` `ts` strings alongside `ts_ms` epoch milliseconds), with structured keyword-search guardrails (`2–128` characters, default 24-hour lookback window when unbounded, and 5-second query timeout).
  - Automatically masks email addresses, sensitive field values (`token`/`password`/`secret`/`signature`/`api_key`/`authorization`/`cookie`), URL query strings/userinfo, Telegram bot tokens, and chat IDs across stdout and stored logs, with structured `feed_id` / `task_id` / `route_id` / `channel_id` / `destination_id` / `plugin_id` instrumentation across the full pipeline.

### Changed

- **Outbox Restart & Graceful Shutdown Hardening (`src/db/repo.rs`, `src/scheduler/mod.rs`, `src/main.rs`)**:
  - Automatically reclaims any orphaned `delivering` outbox leases immediately on startup (`Database::reclaim_orphaned_deliveries`) while preserving checkpoints and attempt counts, and checks the shutdown cancellation token between outbox tasks so in-flight deliveries finish cleanly without claiming new work (recommended `stop_grace_period: 30s`).
- **Plugin Kernel Optimizations (`src/plugins/mod.rs`, `web/src/views/RoutesView.tsx`, `web/src/views/PluginsView.tsx`)**:
  - Cached plugin enabled states and loaded JS plugin manifests/scripts in an in-memory `RwLock` invalidated on every mutation; added route-level processor execution ordering (`RouteOptions.plugin_order` with up/down arrows in the route editor), per-plugin 15s `on_render` timeouts with non-strict error isolation, localized `description_i18n` rendering, and `min_core`/`api_version` marketplace compatibility checks.
- **WebUI Outbox Table & MCP Settings Redesign (`web/src/views/TasksView.tsx`, `web/src/views/SettingsView.tsx`)**:
  - Rebuilt the Outbox queue table with `table-fixed` + `<colgroup>` (zero horizontal overflow at `≥ lg`, merged Status & Timing column, 2-line clamped Diagnostics with full hover tooltip, structured `DeliveryTaskDto.has_warnings` warning badges, fixed Retry All Dead-Letter button state, icon action buttons, and vertical card layout on `< lg` viewports).
  - Compacted the System Settings MCP panel with a copyable Endpoint pill, single-row token issuance bar with segmented scope toggle and expandable public tool chips, compact token rows, and a tabbed client configuration reveal modal (Claude Desktop / Cursor / Generic JSON).

## [0.3.0] - 2026-11-23

### Added

- **Built-In Plugin Framework (Protocol v1) & Marketplace (`src/plugins/`, `migrations/0003_plugins_and_smtp_compliance.sql`, `ElleryHe/FeedCourier-Plugins`)**:
  - Introduced FeedCourier Plugin Protocol v1 (`api_version: "1"`) with delivery-time `on_render` hooks (and reserved `on_ingest` / `on_delivered` hook contracts for future releases), non-destructive `RenderOverrides` (`content_html`, `primary_link`, `warnings`), per-route plugin configuration stored in `RouteOptions.plugins`, and SQLite tables `plugins`, `plugin_instances` (ChaCha20-Poly1305 encrypted), and `plugin_link_cache` (automatically pruned after 90 days of inactivity).
  - Added `/api/v1/plugins`, `/api/v1/plugins/{id}`, `/api/v1/plugins/{id}/instances*` (with single-transaction `409 Conflict` route-reference delete protection, live connectivity tests, automatic cache clearing on `api_url` change, and per-provider cache controls), and `/api/v1/plugins/market` (SSRF-guarded remote index loader with 6-hour remote cache, 60-second negative cache on compiled `src/plugins/market_snapshot.json` fallback, `PLUGIN_INDEX_URL` override, and strict `http(s)://` validation on `homepage`/`repository` links).
  - Scaffolded the independent [`ElleryHe/FeedCourier-Plugins`](https://github.com/ElleryHe/FeedCourier-Plugins) registry repository (`schema/manifest.schema.json`, `registry/link-rewrite.json`, zero-dependency Node.js 24 validator/index builder, and GitHub Actions workflows validating `registry/**`, `schema/**`, and root `index.json` with `--check --verify-index`).
  - Added the WebUI **Plugins** console (Installed + Marketplace tabs, bespoke YOURLS form plus a generic `instance_schema`-driven dynamic provider form renderer for non-YOURLS plugins, provider CRUD/test/cache controls, schema-driven collapsible route plugin options, optional plugin selector in the **Feed Preview** Debug Push bar, route card plugin badges, and amber partial-rewrite warnings in the Outbox view).
- **First-Party Link Rewrite (YOURLS) Plugin (`src/plugins/link_rewrite.rs`)**:
  - Added built-in YOURLS link rewriting supporting multiple encrypted provider instances, `signature` (recommended), `timed_signature` (`md5(timestamp + token)`), and `password` authentication modes, duplicate-URL (`code: "error:url"`) handling, `exclude_domains` (`*.example.com` wildcard matching with trailing-dot normalization + automatic provider self-host skip), `pass_title`, fail-closed `use_proxy`, and `strict_mode` (whole-task retry on failure vs. default per-URL graceful degradation with task warnings).
  - Enforced a 50-uncached-URL per-article cap (after batch `IN (...)` cache lookup), 4-way concurrency, 5-second per-URL timeout, `64 KiB` response limit, and SQLite short-link caching (`plugin_link_cache`). Uses an HTML5 attribute state machine (skipping `<script>` and `<style>` blocks, preserving trailing `/` on unquoted `href`) to rewrite only HTTP/HTTPS `<a href>` and primary links—preserving all media `src` URLs, Telegram `link_preview_options.url`, SMTP compliance links, and Notion's original `Link` column.
- **SMTP Per-Recipient Compliance, Double Opt-In & RFC 8058 One-Click Unsubscribe (`src/channels/smtp.rs`, `src/api/public.rs`, `src/crypto.rs`)**:
  - Switched outbox SMTP delivery to individual per-recipient envelopes (single `To:` address, deterministic per-recipient `Message-ID`, 1-second inter-recipient delay with lease renewal, and `sent_recipients` checkpoint resume; quota ledger continues counting 1 per article task). Destination `test` and feed preview `debug_push` strictly deliver only to `verified` recipients via isolated single-`To:` envelopes with compliance headers (returning an error when 0 verified recipients exist), while account-level `test` (without `destination_id`) sends a self-test email only to `from_address`.
  - Added `smtp_recipients` (keyed by HKDF-derived `address_hmac` with zero plaintext emails stored in table), `channel_destinations.auto_paused`, and `/api/v1/destinations/{id}/recipients*` endpoints for manual-trigger double opt-in verification: 6-digit SHA-256 hashed codes (30-minute TTL, max 5 attempts that atomically clear the active code and invalidate `/v/{token}`, atomic write-pool 60-second resend cooldown and 5/hour cap with `Retry-After` header and WebUI countdown), optional `/v/{token}` confirmation links when `PUBLIC_URL` is configured, immediate wakeup of deferred tasks upon verification, administrator unsubscribe/reactivate controls, recipient-only 5xx hard-bounce classification (`5.1.1`/`5.1.2`/`5.1.3`/`5.1.6`/`5.1.10` or recipient-unknown `550`/`551`/`553` mark `bounced`, while auth/quota/content 5xx abort without harming verified subscribers), and **`auto_paused` automatic recovery** (when all recipients unsubscribe or hard-bounce, destinations transition to `enabled = false, auto_paused = true` and automatically resume upon re-verification while manually disabled destinations remain paused).
  - Added `PUBLIC_URL` (environment variable or WebUI **Settings**), **`TRUST_PROXY`** (default `false`), optional CAN-SPAM `sender_identity` on SMTP accounts, RFC 8058 headers (`List-Unsubscribe`, `List-Unsubscribe-Post: List-Unsubscribe=One-Click`, `List-Id: <dest-{id}.{from_domain}>`, `Auto-Submitted: auto-generated`), and unauthenticated `/u/{token}` & `/v/{token}` endpoints registered before SPA fallback (with bare `/u/` & `/v/` returning public `404` and relative `action=""` forms for subpath compatibility).
  - Added automatic pre-v0.3.0 online `VACUUM INTO` snapshot backup (`<DATA_DIR>/pre-v0.3.0-backup.db`) before migration `0003` whenever any business table (`feeds`, `channels`, `channel_destinations`) is non-empty (cleaning up partial backups/sidecars on failure), plus idempotent startup backfill (`backfill_legacy_smtp_recipients`, `status = 'verified'`, `consent_method = 'legacy'`, marked by `system_settings.smtp_recipient_model_version = 1`).
- **MCP `list_plugins` & Route Plugin Configuration (`src/mcp/tools.rs`)**:
  - Expanded `/mcp` to **10 tools** by adding `readonly` secret-free `list_plugins` (exposing only plugin/provider IDs, names, hooks, and enabled status), and added `plugins` support to `configure_route` and `list_feeds_status`.
- **Bilingual Plugins & SMTP Compliance Documentation (`docs/`)**:
  - Added the **Plugins / 插件** documentation section with a build-time VitePress marketplace loader (`docs/.vitepress/plugins.data.ts`, remote fetch with snapshot fallback), YOURLS setup & `SSRF_ALLOWLIST` guide, Protocol v1 development reference, and Nginx/Caddy reverse-proxy examples exposing only `/u/` and `/v/`.

### Changed

- **Telegram Rich Message & Compact Card Typography Polish (`src/channels/telegram.rs`)**:
  - **Rich Message**: Demoted article titles one notch further to plain-foreground `<h3>` (removing full-title hyperlink blue in favor of the bottom **"Read original"** pill button), raised body heading offset to `heading_offset = 3` (`h1→h4`, `h2→h5`, `h3+→h6`), compacted `<footer>` timestamps to `YYYY-MM-DD HH:MM` in the route timezone (SMTP emails retain explicit `(UTC±HH:MM)` offsets), and automatically degraded content/entity `400 Bad Request` errors once to `CompactCard`.
  - **Compact Card**: Redesigned into an editorial card layout — bold title at top, `<blockquote>` summary (auto-upgrading to collapsible `<blockquote expandable>` above `300` UTF-16 units, cleanly grapheme-cluster / word-boundary truncated at `<= 800` units with smooth entity-expansion budget backoff, omitting duplicate title summaries, and inserting invisible zero-width non-joiners to stop false-positive blue highlights on `/commands`, `@scoped/packages`, and explicit filenames like `README.md` / `sku.go` while preserving inline `http(s)://` URLs, email addresses, and bare domains like `notion.so`), bottom italic `Source · Author · YYYY-MM-DD HH:MM` metadata, and a native inline URL button (`reply_markup`) matching Rich Message while keeping `http(s)://`-validated `link_preview_options.url` on the original canonical URL.
- **Account & Destination Delete Reference Guard (`DELETE /api/v1/channels/{id}`, `DELETE /api/v1/destinations/{id}`)**: Deleting a channel account or destination still referenced by one or more routes now atomically returns **`409 Conflict`** listing `referencing_routes`, requiring explicit `?cascade=true` to cascade-delete it together with its referencing routes.
- **Fail-Closed `use_proxy` & Direct TCP/TLS SMTP Clarification (`src/net/mod.rs`, `src/channels/smtp.rs`, `web/`)**: Enabling `use_proxy: true` on any feed, HTTP channel, preview, or plugin without a configured global `OUTBOUND_PROXY` now fails closed with an explicit error instead of silently leaking the host's direct egress IP. Clarified that SMTP accounts connect over native TCP/TLS directly (HTTP/SOCKS outbound proxies do not apply) and hid the SMTP proxy toggle in the WebUI.
- **Notion 8-Column Standard Schema (`Short URL`)**: `POST /api/v1/channels/notion/init-db` now provisions an optional `Short URL` (`url`) property alongside the 7 existing columns (`NotionColumnMapping::standard_8_column()`, while `NotionColumnMapping::default()` leaves `short_url: None` for backward compatibility with existing 7-column databases) so Notion destinations preserve the original article permalink in `Link` while recording shortened URLs from route plugins in `Short URL` when mapped (`inspect-schema` detects and optionally patches it).

### Security

- **Zero-PII HKDF/HMAC Public Compliance Tokens, `TRUST_PROXY` Rate Limiting & Strict Email Auto-Escaping (`src/crypto.rs`, `src/api/public.rs`, `src/channels/smtp.rs`)**:
  - Derived domain-separated HKDF-SHA256 subkeys (`fc-smtp-addr-v1`, `fc-unsub-v1`, `fc-verify-v1`) with `std::hint::black_box` constant-time validation, kept `GET /u/{token}` and `GET /v/{token}` strictly read-only against mail-scanner prefetch, and masked recipient emails across `diagnostic_log`, `bounce_diagnostic`, and default SMTP destination names.
  - Enforced `ConnectInfo<SocketAddr>` client IP extraction by default (`TRUST_PROXY=false`, reading `X-Real-IP` or rightmost proxy-appended `X-Forwarded-For` only when `TRUST_PROXY=true`) with an `8,192`-bucket hard cap (`30 req / 60s`), `4 KiB` request body limit, `X-Robots-Tag: noindex, nofollow`, strict CSP, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store`.
  - Enabled strict `minijinja::AutoEscape::Html` on `"email.html"` templates so all untrusted metadata is uniformly HTML-escaped while only `ammonia`-sanitized body HTML passes through `| safe`.
- **Plugin SSRF, Fail-Closed Proxy, URL Validation & Secret Isolation (`src/plugins/`)**: Routed all plugin API calls (YOURLS) and remote marketplace index fetches (`PLUGIN_INDEX_URL`) through `ProtectedHttpClient` with connect-time `SsrfDnsResolver`, `SSRF_ALLOWLIST` enforcement, and fail-closed `use_proxy`, restricted marketplace `homepage`/`repository` links to `http(s)://`, encrypted provider configs at rest with ChaCha20-Poly1305, masked secrets in `/api/v1/plugins*`, and omitted all credentials/URLs from MCP `list_plugins`.

### Fixed

- **Pre-DDL Backup Sidecar Hygiene (`src/db/mod.rs`)**: Verified both target `.db` and companion `-wal`/`-shm` sidecar non-existence before `VACUUM INTO` (appending collision suffixes when needed) and cleaned up residual sidecars (and partial backup files on failure) after backup completion.
- **Notion `database_id` → `data_source_id` Transactional Auto-Writeback (`src/channels/notion.rs`, `src/db/repo.rs`)**: Re-read and updated `channel_destinations.encrypted_config` inside a single `write_pool` transaction after `404 object_not_found` fallback resolution so subsequent deliveries avoid extra 404 round-trips without overwriting concurrent `column_mapping` edits.
- **Semicolon-Aware HTML5 Entity Decoding & Responsive Percentage Image Widths (`src/ingest/html.rs`, `src/channels/smtp.rs`)**: Upgraded HTML attribute decoding to single-pass semicolon-aware HTML5 decoding (preserving unescaped query parameters such as `&copy=2` / `&reg=us`), and normalized SMTP percentage image widths so fractional percentages remain in inline CSS (`style="width:33.3%;..."`) while HTML `width` carries the `592px`-scaled integer pixel equivalent (`width="197"`), `0%` stays `0`, and positive sub-1% widths clamp to `1%`.
- **Bilingual Release Pipeline Documentation Parity (`docs/zh/reference/releasing.md`)**: Aligned the Chinese Mermaid release workflow diagram with the English reference.

## [0.2.0] - 2026-11-22

### Breaking Changes

- **Two-Layer Delivery Channel Model (`Channel Account` + Multiple `Destinations`)**:
  - Split delivery channels into a **Channel Account** (`channels` — storing encrypted account credentials, outbound proxy toggle, shared pacing/jitter, rolling hourly/daily quotas, and shared cooldowns) and one or more child **Destinations** (`channel_destinations` — storing independently encrypted Telegram `chat_id`/`message_thread_id`, SMTP `to_addresses`/`reply_to`, or Notion `data_source_id`/`column_mapping`, each with its own enable toggle and connectivity test).
  - **Automatic Atomic SQLite Migration & Pure Pre-DDL Backup**: On first startup against an existing `v0.1.x` database, `Database::connect` creates a consistent online `VACUUM INTO` snapshot at `<DATA_DIR>/pre-v0.2.0-backup.db` **before** `migrations/0002_channel_destinations.sql` runs—producing a pure `v0.1.x` SQLite snapshot compatible with rolling back directly to `v0.1.6` (if a backup already exists, a UTC-timestamped `pre-v0.2.0-backup-<timestamp>.db` file is written without overwriting it). `Database::migrate_channels_to_v2` then splits all pre-v0.2.0 channels inside a single SQLite transaction: legacy SMTP rows merge **only** when `host`, `port`, `username`, `password`, `security`, and `from_address` all match, SMTP `credential_group_key` includes the password SHA-256 digest (keeping distinct API keys under a shared username such as SendGrid's `apikey` isolated), merged quotas/pacing/cooldown/proxy are aggregated from **enabled** legacy channels (falling back to all rows only when every merged channel is disabled), trailing 24-hour deliveries are backfilled into `delivery_quota_ledger`, all `routes` and `delivery_tasks` (including `delivered` and `dead_letter` history) are repointed with a post-migration `destination_id IS NOT NULL` integrity check, and `system_settings.channel_model_version = 2` is recorded for idempotency.
  - **Telegram Bot API SSRF Enforcement (Upgrade Note for Local Bot API Servers)**: All Telegram Bot API requests—including official `https://api.telegram.org` and custom `api_base_url` / self-hosted Local Bot API servers—now enforce connect-time `SsrfPolicy` DNS validation (sharing the hot-reloadable `SSRF_ALLOWLIST`) with automatic redirects disabled, and `api_base_url` only allows `http`/`https` URLs without userinfo, query, or fragment (SSRF denials return `403 ssrf_blocked`). Existing internal Local Bot API endpoints are **not** auto-allowlisted: operators running a Local Bot API server on a private/loopback/Docker address must explicitly add its hostname or IP/CIDR to `SSRF_ALLOWLIST`.
  - **Shared Account-Level Rate Limiting & Persistent Quota Ledger (`delivery_quota_ledger`)**: Minimum interval, random jitter, rolling hourly/daily quotas, and upstream `429` cooldowns are enforced across all destinations belonging to the same Channel Account and any sibling accounts sharing `credential_group_key` (applying the strictest effective quota across the group). Rolling 1h/24h quota counts and `last_completed_at` pacing timestamps are stored in the new `delivery_quota_ledger` table (without business foreign keys, pruned after 24 hours), so deleting feeds, routes, or destinations—or clearing feed cache—never resets quota usage or pacing timestamps.
  - **REST API & MCP Destination Targeting**: Route creation/updates (`POST`/`PATCH /api/v1/routes`, MCP `configure_route`) and debug pushes (`POST /api/v1/feeds/preview/push`, MCP `test_push_feed_entry`) now take `destination_id` as the primary target. Legacy `channel_id` payloads remain accepted when the account owns exactly one destination and return a validation error when multiple destinations exist. Added `/api/v1/channels/{id}/destinations`, `/api/v1/destinations/{id}`, and `/api/v1/destinations/{id}/test`; `POST /api/v1/channels/{id}/test` now verifies account credentials when `destination_id` is omitted.

### Added

- **Auto-Fetched Account & Destination Default Names**: Leaving the display name blank when creating a Channel Account or Destination automatically derives it from Telegram `getMe` (`@username`) / `getChat` (group or channel title), SMTP `from_address` / first recipient address, or Notion `/v1/users/me` integration name / database title.
- **Per-Route Timezone Override (`RouteOptions.timezone`)**: Routes now accept an optional IANA timezone (e.g., `Asia/Shanghai`, `America/New_York`) that overrides the system timezone for that route's delivery time windows/weekdays, SMTP email article timestamps, and Telegram rich-message `<footer>` timestamps—formatted with explicit UTC offsets such as `2026-11-08 11:00 (UTC+08:00)`. Configurable in the WebUI route editor, REST API, debug push, and MCP (`configure_route`, `test_push_feed_entry`).
- **Feeds List Tag Filter, Persistent Sort & Pagination**: Narrowed the Feeds search box to feed title and URL; added a single-select **Tag** filter dropdown (with per-tag counts and an **Untagged** option), a persistent **Sort** control (added time or `Intl.Collator` CJK/Latin-aware title, ascending/descending), and **15 / 30 / 50** per-page pagination persisted in `localStorage`.
- **Channels & Routes Page Filters**: Added a **Channel Kind** filter (`All` / `Telegram` / `SMTP` / `Notion`) to the **Channels** view and cascading **Channel Kind → Account** filters to the **Routes** view.
- **Semantic Outbox Queue Status Colors**: Standardized Outbox badges, HTTP/SMTP status codes, attempt-count escalation (`1` neutral, `≥ 2` amber, maxed red), and status-matched diagnostic log text so successful delivery logs no longer render in red.

### Changed

- **Telegram Rich Message Typography (`telegram-rich 0.0.2`)**: Upgraded to `telegram-rich 0.0.2` and refined `rich_message` layout—demoting article titles from `<h1>` to `<h2>`, moving `Source · Author · Localized Publish Time` into a native Telegram `<footer>` below the title, inserting an `<hr>` divider before the body, enabling `heading_offset = 2` (`h1→h3`, `h2→h4`, …, up to `h6`), and enabling `group_consecutive_media = true` to merge 2+ consecutive images into `<tg-collage>` (or `<tg-slideshow>` when exceeding collage limits).
- **Redacted MCP Destinations Discovery (`list_feeds_status`)**: Exposed secret-free `destinations` summaries (`id`, `channel_id`, `name`, `kind`, `enabled`) both nested under each channel and as a top-level list without ever leaking credentials, email addresses, `chat_id`, or `data_source_id`; `inspect_failed_deliveries` now includes `destination_id` and `destination_name`.
- **Pacing & Jitter Documentation**: Clarified that random jitter (`0..=jitter_max_secs`) is sampled independently after every delivered task (never shared across a batch) and held in memory only (after a restart, the first delivery enforces `min_interval_secs` from SQLite `delivery_quota_ledger` `last_completed_at`).
- **In-Flight Task Synchronization on Route Updates (`PATCH /api/v1/routes/{id}`, MCP `configure_route`)**: Changing a route's target destination atomically repoints pending `queued`, `deferred`, and `retrying` tasks to the new `destination_id` (clearing `checkpoint_json` and resetting `attempt_count = 0`, while leaving active `delivering` tasks untouched). Changing `active_windows`, `active_weekdays`, or `timezone` immediately resets `next_attempt_at = now` on `queued` and `deferred` tasks and wakes the outbox dispatcher.
- **Explicit SMTP Password Clearing (`PATCH /api/v1/channels/{id}`)**: Omitting `password` continues to preserve the existing encrypted SMTP password, while explicitly passing `"password": null` clears an optional SMTP password.

### Fixed

- **DST-Safe Delivery Windows & Strict Equal-Boundary Validation (`src/schedule.rs`)**: Handled Daylight Saving Time transitions cleanly—spring-forward gaps clamp window boundaries forward to the first valid local instant, and fall-back ambiguous intervals use the earliest occurrence for window starts and the latest occurrence for window ends. Restricted all-day equal-boundary windows strictly to `00:00`–`00:00` (or an empty `active_windows` list), rejecting any other `start == end` window with `400 Bad Request`.
- **SMTP Responsive Images, Figures, Tables & Code Blocks (`src/channels/smtp.rs`)**: Rewrote `<img>` tags in email bodies with Outlook-compatible `width="592"` (preserving explicitly narrower widths and relative percentage widths), stripped fixed `height` attributes, and added responsive inline CSS (`max-width:100%;height:auto`) alongside `<figure>`/`<figcaption>`, `<table>`, and `<pre>` width/overflow rules and `<head>` CSS fallbacks so wide feed images and tables no longer overflow the `640px` email card.

## [0.1.6] - 2026-11-18

### Added

- **Feed Debug Push (`POST /api/v1/feeds/preview/push`, WebUI preview modal, MCP `test_push_feed_entry`)**: send the latest (or any previewed) live item of a subscribed or ad-hoc feed straight to a chosen channel with a chosen Telegram mode and delivery language. Stateless — no fingerprints, queue tasks, or quota usage; Notion pages use a `test-` prefixed `FC-ID`, so the same item can be re-pushed while tuning.
- **Per-Feed Cache Clearing (`POST /api/v1/feeds/{id}/clear-cache`, MCP `manage_feed` `clear_cache`)**: wipes a feed's entries/fingerprints/history tasks and HTTP validators, and optionally re-polls immediately to queue the full backlog again.
- **Global Queue Pause & Scheduled Resume (`GET`/`PUT /api/v1/tasks/queue`, MCP `manage_outbox_queue`)**: pause delivery now or until a time/duration while feeds keep polling and tasks accumulate; on resume everything is delivered as one merged chronological stream.
- **Route Delivery Windows & System Timezone**: routes accept daily `active_windows` (`HH:MM`–`HH:MM`, midnight-wrapping) and `active_weekdays`; outside a window tasks stay queued with `next_attempt_at` set to the next window start. The IANA system timezone is configured via `TIMEZONE`/`TZ` or *Settings* (default `America/Los_Angeles`; the English quick start sets `TZ=America/Los_Angeles`, the Chinese one `TZ=Asia/Shanghai`).
- **Administrator Username & TOTP Two-Factor Authentication**: the WebUI login now uses a username (default `Courier`, override with `ADMIN_USERNAME`) so password managers autofill correctly. *Settings → Account & Security* adds RFC 6238 TOTP (QR + manual secret, encrypted at rest, replay protection), 10 single-use recovery codes, password/username changes (other sessions are revoked on password change), a two-step login challenge with failure throttling, and `RESET_2FA=true` for emergency recovery.
- **MCP**: `configure_route` gains `locale`, `active_windows`, `active_weekdays`; `list_feeds_status` reports `timezone` and queue state; two new admin tools `manage_outbox_queue` and `test_push_feed_entry` (9 tools total).

### Changed

- **Chronological Backlog Delivery**: new/backlog items are now stored and enqueued oldest → newest (reverse feed order or explicit `published_at`), and the outbox claims tasks by `COALESCE(published_at, discovered_at)`, so a non-silent new subscription no longer pushes the newest article first and several feeds merge into one ordered stream.
- **Delivery Language Is Per Route**: `RouteOptions.locale` (default = the WebUI language when the route is created) controls SMTP/Telegram template language; routes created before this release inherit the previous system language. The WebUI language switcher is a browser-local preference again (sidebar bottom-left / mobile top bar) and no longer changes delivery.
- Channel connectivity tests use the current WebUI language.

## [0.1.5] - 2026-11-18

### Added

- **Release Changelog RSS 2.0 & Atom 1.0 Feeds (`docs/.vitepress/config.mts`, `CHANGELOG.md`)**:
  - Added static build-time generation of `/feed.xml` (RSS 2.0) and `/atom.xml` (Atom 1.0) directly from `CHANGELOG.md`, complete with `<link rel="alternate" type="application/rss+xml">` and `application/atom+xml` auto-discovery headers, top-bar RSS social link, and README links so users can subscribe to FeedCourier's own release notes.
- **Documentation Site SEO Hardening, IndexNow & `llms.txt` (`docs/`, `.github/workflows/indexnow.yml`)**:
  - Added build-time generation of `/llms.txt` (structured English documentation index and page summaries) and `/llms-full.txt` (complete single-file plain-text Markdown documentation) with `<link rel="alternate" type="text/plain" href="https://feedcourier.ellery.me/llms.txt" />` discovery.
  - Added Cloudflare Workers Static Assets `docs/public/_headers` (`X-Robots-Tag: noindex, nofollow` on `*.workers.dev/*`) and set `"workers_dev": false` in `docs/wrangler.jsonc` so preview/worker subdomains cannot compete with `https://feedcourier.ellery.me` in search rankings.
  - Added legacy version route isolation (`noindex, follow`, canonical rewrite to the latest version path, and `sitemap.xml` exclusion for `/v<N>/*` or `version: legacy` frontmatter).
  - Added optional IndexNow key-file emission (`/<INDEXNOW_KEY>.txt`) at build time and `.github/workflows/indexnow.yml` to automatically push modified documentation and feed URLs to `https://api.indexnow.org/indexnow` after merges to `main`.
- **Automated Release Tagging on `main` (`.github/workflows/release.yml`)**:
  - Updated the release workflow to trigger on `push` to `main` (alongside manual `v*` tag pushes): when `[package].version` in `Cargo.toml` does not yet have a corresponding `v<version>` Git tag, the workflow automatically creates and pushes the tag before building multi-platform binaries, multi-arch Docker images, and the GitHub Release.

### Changed

- **Unified Console & Delivery Language Setting in System Settings (`web/src/views/SettingsView.tsx`, `web/src/components/AppShell.tsx`, `web/src/App.tsx`)**:
  - Relocated the console language selector (`English` / `简体中文`) from the sidebar footer and mobile top bar into **System Settings**, accompanied by an explicit helper notice explaining that switching the console language also updates the delivery template language for newly dispatched SMTP, Telegram, and Notion notifications (`AuthGateView` retains a login-screen language toggle prior to authentication).
  - Hydrated the active WebUI locale from `/api/v1/settings` (`system_settings.locale`) upon authentication so new browser sessions reflect the server's configured language.
- **GitHub Actions Runner Upgrades (`.github/workflows/release.yml`, `.github/workflows/ci.yml`)**:
  - Upgraded the macOS release binary runner from `macos-latest` to `macos-26` (`aarch64-apple-darwin` + `x86_64-apple-darwin` cross-compilation), upgraded `actions/upload-artifact` to `@v7`, and pinned `ubuntu-24.04` across all Linux CI and release jobs.

### Fixed

- **Scheduled Feed Polling Stall & UTF-8 HTML Entity Slice Panic (`src/ingest/html.rs`, `src/scheduler/mod.rs`, `src/db/repo.rs`, `web/src/views/FeedsView.tsx`)**:
  - Fixed a byte-index slice panic in `decode_basic_html_entities` (`&s[i..limit]` when `i + 12` landed inside a multi-byte UTF-8 character after an unescaped `&` in feed titles or author names) that terminated the background scheduler loop and left `next_poll_at` timestamps frozen in the past.
  - Isolated each scheduled feed poll inside its own `tokio::spawn` task with a hard `90s` timeout and outer `catch_unwind` recovery so a slow or panicking feed can never stall the scheduler loop or block sibling feeds in the same batch.
  - Clamped overdue `next_poll_at` timestamps to `now` when updating a feed's `poll_interval_minutes`, and added a `30s` `refetchInterval` on the WebUI **Feeds** view so background scheduler polls update relative timestamps live.
- **WebUI Theme Mode Reactivity & Dark-Mode Text Selection Contrast (`web/src/components/AppShell.tsx`, `web/index.html`)**:
  - Replaced per-component `useThemeMode` state with a shared `useSyncExternalStore` theme store and live `matchMedia('(prefers-color-scheme: dark)')` listener so desktop and mobile theme controls stay synchronized and `system` mode reacts immediately to OS appearance changes.
  - Added explicit dark-mode text selection styling (`dark:selection:bg-emerald-500/30 dark:selection:text-emerald-50`) on `<body>` in `web/index.html` so highlighted text remains clearly legible on dark backgrounds.

## [0.1.4] - 2026-11-18

### Added

- **System Locale Persistence & Localized Push Templates (`src/channels/`, `src/api/`, `web/`)**:
  - Added `AppLocale` (`en` / `zh-CN`) backed by SQLite `system_settings.locale` (with optional `LOCALE` environment variable preset and partial `{ "locale": ... }` hot-updates on `GET`/`PUT /api/v1/settings`), automatically synchronized whenever the administrator signs into the WebUI or switches UI languages.
  - Localized fixed notification strings across Telegram (`Link` / `链接`, `Media N` / `媒体 N`, `Read original` / `阅读原文`, truncation notice, and channel test messages) and SMTP email templates (`Read original →` / `阅读原文 →`, truncation notice, and footer).

### Changed

- **Native Multi-Runner Container Builds & Cargo Dependency Layer Caching (`.github/workflows/release.yml`, `Dockerfile`)**:
  - Replaced QEMU user-mode `linux/arm64` emulation in the release workflow with parallel native builds on `ubuntu-24.04` (`linux/amd64`) and `ubuntu-24.04-arm` (`linux/arm64`) using `push-by-digest`, followed by `docker buildx imagetools create` multi-arch manifest merging.
  - Added a version-neutral `cargo-recipe` manifest sanitization stage in `Dockerfile` so Cargo dependency compilation layers remain cached across semantic version bumps.
- **Telegram `media_mode` Hyperlink Captions (`src/channels/telegram.rs`)**:
  - Switched `MediaMode` captions and zero-media fallback messages to `parse_mode: "HTML"`, rendering the source permalink as a clean `<a href="...">Link</a>` (`链接` in `zh-CN`) hyperlink and compactly appending oversized media fallbacks on the same line (` · Media N` / ` · 媒体 N`).
- **Minimalist OpenGraph & Social Preview Banner (`docs/`)**:
  - Replaced `docs/public/og-image.png` with a streamlined `1280×640` (`2:1`) dark topographic signal-wave brand banner (`og:image:width = 1280`, `og:image:height = 640`).

### Fixed

- **Telegram `media_mode` Inline Video Playback & Pure-Rust MP4 Metadata Extraction (`src/channels/telegram.rs`)**:
  - Bypassed Telegram's direct URL pass-through for `Video` attachments and ambiguous/extensionless `<enclosure>` items so origin CDNs omitting `.mp4` extensions or serving `application/octet-stream` never cause Telegram to silently downgrade videos into unpreviewable `Document` files.
  - Added magic-byte container sniffing (`sniff_media_bytes`) to promote misclassified attachments and normalize video multipart uploads to `video/mp4` + `.mp4`, paired with a zero-dependency ISO-BMFF (`MP4`/`MOV`/`M4V`) `moov -> mvhd / tkhd / stsd` parser (`parse_mp4_metadata`, including 90°/270° portrait rotation matrix handling) so `sendVideo` and `sendMediaGroup` (`InputMediaVideo`) always carry `supports_streaming: true`, `width`, `height`, and `duration`.

## [0.1.3] - 2026-11-16

### Added

- **WebUI Bilingual (`English` / `简体中文`) Internationalization (`web/`)**:
  - Added zero-dependency, strongly typed English and Simplified Chinese dictionaries (`web/src/i18n/en.ts`, `web/src/i18n/zh.ts`, `web/src/i18n/index.tsx`) with automatic browser language detection (`zh*` → `zh-CN`, fallback `en`), `localStorage` (`fc-locale`) persistence, and live `<html lang>`, page title, and relative-time formatting synchronization.
  - Added one-click language switching and full bilingual UI coverage across `AuthGateView`, `AppShell` (desktop sidebar and mobile top bar), `OverviewView`, `FeedsView`, `ChannelsView`, `RoutesView`, `TasksView`, `SettingsView`, and shared UI primitives while preserving raw backend diagnostic logs intact.
- **Documentation Site `robots.txt` & Static Build-Time SEO (`docs/`)**:
  - Added `docs/public/robots.txt` (`Allow: /`, `Sitemap: https://feedcourier.ellery.me/sitemap.xml`) and a `1200×630` static social preview card (`docs/public/og-image.png`).
  - Added unique `description` frontmatter across all 34 English and Simplified Chinese documentation pages, and configured VitePress `transformHead` to inject `<link rel="canonical">`, bidirectional `hreflang` (`en-US`, `zh-CN`, `x-default`), Open Graph / Twitter Card metadata, `404` `noindex`, and home-page `Schema.org` `SoftwareApplication` JSON-LD at static build time.

### Changed

- **Container Entrypoint Automatic Bind-Mount Ownership & Privilege Drop (`Dockerfile`, `docker-entrypoint.sh`)**:
  - Added `docker-entrypoint.sh` using pre-installed `setpriv` (`util-linux` in `debian:bookworm-slim`) so containers started as `root` automatically create/fix ownership on `$DATA_DIR` (`/data`) and `exec` as non-root `10001:10001` (PID 1) with `--inh-caps=-all`, while passing through directly when started with `--user`.
  - Added `shellcheck` linting and a root-owned `0755` bind-mount privilege-drop verification step to `.github/workflows/ci.yml`.

## [0.1.2] - 2026-11-15

### Added

- **Dedicated Architecture & Development Manual Topics (`docs/`)**:
  - Split the VitePress documentation site into two independent sections with dedicated sidebars—**User Guide** and **Architecture Manual**—and added quick top-bar navigation links for **Overview** and **Quick Start**.
  - Added dedicated bilingual technical reference pages for **[Channel Protocols & Delivery](https://feedcourier.ellery.me/reference/channel-protocols)** (SMTP `minijinja` rendering, Telegram Bot API 10.4 `sendRichMessage` / media batching, and Notion `2026-03-11` Markdown v2 / async tasks) and **[Security & Isolation](https://feedcourier.ellery.me/reference/security)** (`ChaCha20-Poly1305` credential storage, WebUI destination lock, `<untrusted_feed_content>` sanitization, and connect-time DNS SSRF guards).
- **CI Dockerfile Build Verification**:
  - Added `docker-web-stage` verification in `.github/workflows/ci.yml` to validate the `Dockerfile` frontend build stage on every push and pull request.

### Changed

- **Documentation & README Tone Refinement**:
  - Rewrote `README.md`, `README.zh-CN.md`, and all bilingual User Guide pages in a clear, factual, user-oriented style, keeping channel setup and MCP guides focused on practical credentials and configuration while relocating low-level API version headers and internal implementation details to the Architecture Manual.
  - Streamlined README header badges (`CI`, `Release` version shield, `Docker Hub`, and `License: AGPL-3.0`), unified human-facing license labels to `AGPL-3.0` across WebUI, REST API, MCP metadata, and documentation, and updated the documentation footer to `Copyright © <currentYear> FeedCourier` with automatic build-time and client-side year synchronization.
- **Container Build & CI Runtime Upgrades**:
  - Upgraded `Dockerfile` Stage 1 builder image from `node:24-alpine` to `node:26-alpine` (Node.js 26 LTS) using `npm install -g pnpm@10` in place of the removed bundled `corepack`.
  - Upgraded GitHub Actions workflows to `actions/checkout@v7`, `pnpm/action-setup@v6`, and `docker/login-action@v4`, and removed the redundant root `wrangler.jsonc` and unused `dockerhub-description` release step.

## [0.1.1] - 2026-11-15

### Added

- **Bilingual VitePress Static Documentation Site (`docs/`)**:
  - 32 bilingual pages (`/` English and `/zh/` Simplified Chinese) covering Quick Start, Configuration & Proxy/SSRF, Operations & Hot Backup, Pacing & Quota Guardrails, SMTP Newsletters, Telegram Bot API 10.4, Notion `2026-03-11`, MCP Client Setup, 7 MCP Tools Reference, MCP Security & Trust Boundaries, System Architecture, SQLite Database Schema, `/api/v1/*` REST API, and Releasing & CI/CD.
  - Cloudflare Workers Static Assets deployment configuration (`docs/wrangler.jsonc`) serving **[feedcourier.ellery.me](https://feedcourier.ellery.me)** with native local search and client-only Mermaid diagram rendering.
- **Unified Brand Logo Suite**:
  - Transparent geometric vector brand assets (`logo-light.svg`, `logo-dark.svg`, `favicon.svg`, and `logo.png`) integrated across GitHub `<picture>` dark/light README headers, the VitePress documentation site, and the embedded React 19 WebUI (`AppShell` sidebar header, `AuthGateView` login/bootstrap card, and browser favicon).
- **CI Documentation Verification & Dependabot Coverage**:
  - Added `Docs Site Build & Link Check` CI job in `.github/workflows/ci.yml` to verify VitePress static builds and fail on dead internal links.
  - Added `/docs` npm dependency update tracking and non-LTS Node.js Docker major ignores in `.github/dependabot.yml`.

### Changed

- **Streamlined Root README Entrypoints**:
  - Rewrote `README.md` and `README.zh-CN.md` into concise bilingual entrypoints (<100 lines) with architecture overview, Docker Quick Start, and structured deep links to `feedcourier.ellery.me`, while removing the legacy root `feedcourier.md` design draft.
- **GitHub Actions Native `node24` Runtime Upgrades**:
  - Upgraded CI and Release workflow actions to native `node24` major releases (`actions/setup-node@v7`, `actions/download-artifact@v8`, `docker/setup-qemu-action@v4`, `docker/setup-buildx-action@v4`, `docker/metadata-action@v6`, `docker/build-push-action@v7`, and `softprops/action-gh-release@v3`).

## [0.1.0] - 2026-11-14

### Added

- **Guarded Feed Ingest & Ephemeral Storage Pipeline**:
  - RSS, Atom, and JSON Feed polling (`feed-rs`) with conditional HTTP caching (`ETag` and `Last-Modified`), keyword/regex route filters, and OPML 2.0 import/export.
  - Optional per-feed Readability full-text extraction (`dom_smoothie`) behind bounded concurrency semaphores with graceful fallback to feed summaries.
  - Permanent 4-tier anti-drift SHA-256 deduplication (native entry ID, canonicalized permalink stripped of tracking parameters, explicit published timestamp + title, and sanitized plain-text prefix).
  - Silent initialization (`silent_init`) for newly added and OPML-imported feeds, zero-refcount `NOT EXISTS` payload garbage collection (`RETENTION_HOURS`), and online `VACUUM INTO` SQLite backups.
- **Lease-Based SQLite WAL Outbox & Scheduler**:
  - Split SQLite WAL connection architecture pairing a serialized single-writer pool (`max_connections = 1`) with a concurrent `query_only = ON` read pool.
  - Atomic `lease_until` task claiming and crash-safe `checkpoint_json` state reconciliation without startup scan races (`queued`, `delivering`, `retrying`, `deferred`, `delivered`, `dead_letter`).
  - Shared-credential anti-spam pacing with configurable minimum interval, random jitter, `429 Retry-After` cooldowns, and rolling hourly/daily quota guardrails.
- **SMTP Newsletter Delivery Channel**:
  - Responsive inline-CSS single-column HTML emails (`minijinja`) with `multipart/alternative` plain-text fallback (`html2text`) sized below Gmail's `102 KB` clipping threshold.
  - SPF/DKIM/DMARC-safe `Force-From` sender alignment, `Auto-Submitted: auto-generated` and per-feed `List-Id` headers, and deterministic fingerprint-derived `Message-ID` headers for client-side deduplication.
- **Telegram Bot API 10.4 Delivery Channel**:
  - `rich_message` mode powered by [`telegram-rich`](https://crates.io/crates/telegram-rich) (`sendRichMessage` Rich HTML normalization, block-boundary truncation within Bot API 10.4 limits, runtime capability probing, and automatic fallback to Compact Card on older Local Bot API Servers).
  - `compact_card` mode (`sendMessage` digest within `4,096` chars with route-level `link_preview` control).
  - `media_mode` with `<enclosure>`, `media:content`, and inline media extraction, Unicode-segmented 3-line captions, zero-disk anti-hotlink multipart streaming fallback, and checkpointed 10-item `sendMediaGroup` batch recovery.
- **Notion `2026-03-11` Delivery Channel**:
  - Zero-friction 7-column database auto-provisioning via `initial_data_source.properties` (`Title`, `Link`, `Source`, `Published`, `State`, `Tag`, `FC-ID`) or binding/patching of an existing `data_source_id`.
  - HTML-to-Markdown v2 normalizer (`htmd`) with dynamic outer code-fence expansion, `5,000`-block boundary truncation, `allow_async: true` background task polling (`/v1/async_tasks/{id}`), and `FC-ID` query reconciliation for effective-once crash recovery.
- **Embedded React 19 WebUI & REST API**:
  - Single-binary embedded React 19 + TypeScript + Vite management console (`rust-embed`) and `/api/v1/*` REST API for feeds, encrypted channels, routes, outbox diagnostics, dead-letter retries, selective HTTP/SOCKS5 proxy routing (`OUTBOUND_PROXY`), and database backups.
- **Native Streamable HTTP MCP Server (`/mcp`)**:
  - Built-in `rmcp` Streamable HTTP endpoint with `readonly` (`list_feeds_status`, `inspect_failed_deliveries`, `preview_feed_latest`) and `admin` (`manage_feed`, `configure_route`, `reset_and_poll_feed`, `retry_dead_tasks`) permission scopes.
- **Multi-Arch Packaging**:
  - Non-root Debian Bookworm runtime container image (`UID/GID 10001`, `/data` volume) and prebuilt release binaries for Linux and macOS (`x86_64` and `aarch64`).

### Security

- **Connect-Time DNS SSRF & Redirect Guard (`src/net/ssrf.rs`)**: All outbound requests to user-supplied or feed-derived URLs validate resolved IPv4/IPv6 addresses prior to TCP connect (blocking loopback, link-local, cloud metadata `169.254.169.254`, and private RFC1918/ULA ranges against DNS rebinding), re-validate every `30x` redirect hop, enforce strict response stream caps, and support explicit `SSRF_ALLOWLIST` CIDR/hostname exceptions.
- **Encrypted Credential Vault & Scoped Auth**: Channel credentials are encrypted at rest with `ChaCha20-Poly1305` AEAD (`master.key`, `0600`); WebUI administrator passwords use `Argon2id` PHC hashing with `HttpOnly` session cookies (`fc_session`); and `/mcp` Bearer tokens are stored exclusively as `SHA-256` hashes.
- **MCP Trust Boundaries & Untrusted Content Framing**: Channel secrets and recipient targets (email addresses, `chat_id`, `data_source_id`) are strictly locked to the WebUI and opaque to `/mcp` tools, while untrusted external feed text surfaced to AI agents is sanitized, truncated, and isolated inside `<untrusted_feed_content>` XML boundary tags (`src/mcp/sanitize.rs`), complemented by `ammonia` HTML sanitization across ingest and delivery pipelines.

[Unreleased]: https://github.com/ElleryHe/FeedCourier/compare/v0.3.8...HEAD
[0.3.8]: https://github.com/ElleryHe/FeedCourier/compare/v0.3.7...v0.3.8
[0.3.7]: https://github.com/ElleryHe/FeedCourier/compare/v0.3.6...v0.3.7
[0.3.6]: https://github.com/ElleryHe/FeedCourier/compare/v0.3.5...v0.3.6
[0.3.5]: https://github.com/ElleryHe/FeedCourier/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/ElleryHe/FeedCourier/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/ElleryHe/FeedCourier/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/ElleryHe/FeedCourier/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/ElleryHe/FeedCourier/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/ElleryHe/FeedCourier/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/ElleryHe/FeedCourier/compare/v0.1.6...v0.2.0
[0.1.6]: https://github.com/ElleryHe/FeedCourier/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/ElleryHe/FeedCourier/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/ElleryHe/FeedCourier/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/ElleryHe/FeedCourier/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/ElleryHe/FeedCourier/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/ElleryHe/FeedCourier/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/ElleryHe/FeedCourier/releases/tag/v0.1.0
