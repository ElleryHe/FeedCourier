---
description: "Push RSS, Atom, and JSON Feed updates to multiple Telegram private chats, groups, forum topics, and channels from a single Bot Account using Rich, Compact, or Media modes — with native pure-Rust .m3u8 HLS video remuxing and show_read_original controls."
---

# Telegram

The Telegram channel delivers articles to **private chats**, **groups**, **supergroup forum topics**, and **broadcast channels**. Under FeedCourier's two-layer channel model, you configure each **Telegram Bot Account** once and attach as many **Destinations** (chats, groups, topics, or channels) as you need. Each route targeting a Telegram destination independently selects its presentation mode (**Rich Message**, **Compact Card**, or **Media Mode**), delivery language, and timezone.

---

## 1. Getting Credentials & Configuring Account + Destinations

1. **Create a Bot**: Message [@BotFather](https://t.me/BotFather) on Telegram and send `/newbot` to receive a **`bot_token`** (for example, `123456789:AAH...`).
2. **Add the Bot to Your Target Chat(s)**:
   - **Private Chat**: Open a chat with your bot and send `/start`.
   - **Group or Forum Supergroup**: Add the bot as a member of the group.
   - **Broadcast Channel**: Add the bot as a channel administrator with the **Post Messages** permission.
3. **Find Each Destination's `chat_id` (and Optional `message_thread_id`)**:
   - **Public Channel or Group**: Use the `@username` (for example, `@mychannel`).
   - **Private Channel or Supergroup**: Use the numeric ID starting with `-100` (for example, `-1001234567890`).
   - **Forum Topic**: If your supergroup has **Topics** enabled and you want messages sent into a specific topic thread, note the topic's integer ID (`message_thread_id`).
4. **Configure in the WebUI**: Go to **Channels → New Channel → Telegram**.

### Telegram Account (Bot) Fields

| Field | Required | Default | Description |
| :--- | :---: | :--- | :--- |
| `name` | No | *Auto-fetched* | Account display name. If left blank, automatically fetched via Telegram `getMe` (`@username`). |
| `bot_token` | Yes | — | Bot Token from `@BotFather` (encrypted at rest; shown masked in the WebUI). |
| `api_base_url` | No | `https://api.telegram.org` | Optional custom Bot API server URL (for reverse proxies or self-hosted Local Bot API servers). Only `http://` or `https://` URLs without userinfo, query string, or fragment are permitted, and all requests enforce connect-time `SsrfPolicy` validation. |

### Telegram Destination Fields (Add Multiple per Bot)

| Field | Required | Default | Description |
| :--- | :---: | :--- | :--- |
| `name` | No | *Auto-fetched* | Destination label. If left blank, automatically fetched via Telegram `getChat` (group, channel, or user title). |
| `chat_id` | Yes | — | Target user ID, group ID (`-100...`), or public channel username (`@mychannel`). |
| `message_thread_id` | No | — | Optional forum topic thread ID for supergroups with Topics enabled. |
| `enabled` | No | `true` | Independently enable or pause this chat/topic without pausing other destinations on the same bot. |

### Account vs. Destination Testing & Shared Limits

- **Test Account**: Calls `getMe` and probes `sendRichMessage` capability on your Bot API server without sending a chat message.
- **Test Destination**: Sends a verification message (in your current WebUI language) to that specific chat or topic.
- **Shared Rate Limits & Quotas**: All destinations under the same Bot Account share `min_interval_secs`, per-delivery random jitter, `hourly_quota`, `daily_quota`, `use_proxy`, and Telegram `429 retry_after` cooldowns. See [Send Rate, Quotas, Windows & Filters](/channels/pacing-and-quotas).

---

## 2. Choosing a Route Delivery Mode

When creating or editing a **Route** that targets a Telegram destination, you can choose one of three delivery modes:

### Rich Message Mode (`rich_message` — Default)

Best for blogs, long-form articles, and technical writing (powered by [`telegram-rich 0.0.2`](https://crates.io/crates/telegram-rich)):
- **Clean Mobile-Friendly Hierarchy**: Renders the article title as a calm, plain-foreground **`<h4>`** (avoiding oversized `<h1>`–`<h3>` titles and distracting full-title link blue), places **`Source · Author · Compact Publish Time`** (in the route's timezone, e.g. `2026-11-08 11:00`) in a native Telegram **`<footer>`** directly underneath, and separates header and body with a horizontal divider (`<hr>`).
- **Automatic Body Heading Demotion**: Original headings inside the article body are demoted by four levels (`h1→h5`, `h2+→h6`) so section headings stay visually subordinate to the article title.
- **Automatic Media Collages, Slideshows & Native HLS (`.m3u8`) Videos**: Two or more consecutive inline images in the article body are automatically grouped into a Telegram **collage** (or a **slideshow** when exceeding collage limits), alongside preserved lists, compact tables, expandable blockquotes, and syntax-highlighted code blocks. Embedded VOD `.m3u8` HLS videos (such as Bluesky `<video poster="..."><source src="...playlist.m3u8" type="application/x-mpegURL">`) are automatically remuxed in pure Rust into Faststart `.mp4` and uploaded natively via `tg://video?id=...` multipart attachments with their poster cover.
- **Read Original Button (`show_read_original`)**: Appends a **"Read original"** / **"阅读原文"** button at the bottom of the message linking to the source article (default `true`; set `show_read_original: false` on the route to hide it while keeping the title clean plain foreground text). Very long articles are cleanly shortened at paragraph/block boundaries with a notice above the button.
- **Automatic Fallback on Older Bot API Servers**: If you connect `api_base_url` to an older self-hosted Local Bot API server that does not support Rich Message delivery, FeedCourier automatically falls back to **Compact Card** mode so messages are still delivered without failing.

### Compact Card Mode (`compact_card`)

Best for high-frequency news feeds, release notes, or group chats where you want short notifications:
- **Clean Direct Editorial Layout**: Renders the **bold article title** at top, followed directly by natural structured paragraphs (`\n\n`) and `• ` bullet list items (bounded at `<= 500` UTF-16 code units with sentence/word-boundary truncation, `<video>`/`<audio>` browser fallback text stripping, and automatic title and leading title-prefix deduplication), an italic bottom **`Source · Author · YYYY-MM-DD HH:MM`** footer (in the route timezone), and an optional native inline URL button (**"Read original"** / **"阅读原文"**, controlled by `show_read_original`).
- **Noise-Free Summary Text**: Automatically inserts invisible zero-width non-joiners (`\u{200C}`) to suppress false-positive Telegram auto-highlighting on `/commands`, `@scoped/packages`, and code/doc filenames (such as `README.md`, `README.fr.md`, `sku.go`) while preserving real `http(s)://` URLs and paragraph breaks.
- Includes a per-route **Link Preview (`link_preview`)** toggle so you can choose whether Telegram expands webpage preview cards below the message (always targeting the original canonical URL even when Link Rewrite shortens the button URL).

### Media Mode (`media_mode`)

Best for photography feeds, comics, illustrations, social updates, podcasts, and video feeds:
- **Media Extraction**: Collects images, videos (including VOD `.m3u8` HLS playlists and `<video poster="...">` covers), and audio attachments from the feed item and article body.
- **Concise Caption**: Keeps captions concise with up to three lines:
  1. **Line 1**: Author name (or feed title if no author is listed).
  2. **Line 2**: The first complete sentence of the article text.
  3. **Line 3** *(optional — controlled by `show_read_original`, `true` by default)*: Hyperlink labeled **`Link`** (`链接` in Simplified Chinese, following the route's delivery language) pointing to the original article.
  *(When `show_read_original: true` and an entry has no media attachments, Media Mode sends the same concise HTML message. When `show_read_original: false`, Media Mode switches to **strict pure-media mode**: all media is sent with zero caption—omitting author, opening sentence, and link—zero-media text-only entries are silently skipped, and failed media never falls back to text links.)*
- **Multi-Item Batching & Reply-to-Root Threading**: When an article produces more than one Telegram message—whether due to `> 10` media items, incompatible media types (e.g. a `Photo` album alongside a `> 20:1` long-strip `Document`), multipart payload splitting (`<= 45 MiB` on standard `api.telegram.org`, lifted to `<= 1950 MiB` on `--local`), or overflow degraded links—Message #1 sends normally with the concise caption and **every subsequent message automatically replies to Message #1** (`reply_parameters` with `allow_sending_without_reply: true`), keeping follow-up photo grids clean with zero extra caption clutter while clearly grouping all parts of the same post (even across `429` checkpoint resumptions).
- **Smart URL Relay, Hybrid Disk-Spool Streaming & Auto-Transcoding**: Images and audio try fast zero-bandwidth direct URL delivery first (skipping URL mode automatically when declared size exceeds Telegram's `5 MiB` URL-photo / `20 MiB` URL-file cap or when a host recently failed Telegram's remote fetcher, cached for `6 hours`). Local fallback serializes downloads per origin host (`1` active stream per host to avoid per-IP multi-connection throttling on proxies like `i.pixiv.re`) while fetching up to `3` distinct hosts concurrently per batch (`4` global permits), using a `30s` per-chunk idle timeout, adaptive transfer/upload ceilings (`180s`–`3600s`), `30s` outbox lease heartbeats, and 1 automatic per-item retry. Payloads `<= 16 MiB` stay in RAM, while larger media (`> 16 MiB`, up to **`50 MiB`** on `api.telegram.org` or **`2000 MiB`** on `--local`) spill to an RAII temporary file under `{DATA_DIR}/tmp_media/`, inspect MP4 dimensions/duration via file `Seek`, and stream directly into multipart uploads in `64 KiB` chunks with `O(1)` RAM. Transient failures trigger a clean outbox batch retry so the complete album delivers intact once origin caches warm—only permanent errors or the final retry attempt degrade individual items to links with a `Delivered (Warn)` diagnostic. Static artwork images exceeding `10 MiB` or `width + height > 10,000` (with aspect ratio `<= 20:1`, up to `50 MiB` standard / `200 MiB` on `--local`) are proportionally downscaled and transcoded to high-quality JPEG (`<= 10 MiB`, alpha composited onto white, OOM-bounded) so they stay inside inline `Photo` albums; extreme-aspect-ratio strips (`> 20:1`), animated images `> 10 MiB`, and `> 200 MiB` originals stream as lossless `Document` files (up to `50 MiB` standard / **`2000 MiB`** on `--local`). Standard MP4 videos and unlabeled `<enclosure>` attachments inspect container magic bytes and MP4 metadata (including portrait rotation) and upload with `supports_streaming: true` and optional `<video poster="...">` cover art.

### Native Pure-Rust HLS (`.m3u8`) Video Support {#native-hls-video}

Starting in `v0.3.3`, FeedCourier natively supports VOD **HLS (`.m3u8`)** video streams in both **`RichMessage`** and **`MediaMode`** with **zero `ffmpeg` dependency**:
- Automatically resolves master and media VOD HLS playlists (e.g., Bluesky `<video poster="..."><source src="...playlist.m3u8" type="application/x-mpegURL">`, as well as extensionless URLs returning `#EXTM3U` playlists).
- Selects the best H.264/AAC variant (`<= 1080p`) that fits within Telegram's **50 MiB** upload limit (for example, preferring `1080p`/`720p` and stepping down to `360p` when needed).
- Fetches playlists and **MPEG-TS (`.ts`)** or **CMAF fMP4 (`.m4s`)** segments through `ProtectedHttpClient` (preserving connect-time DNS-rebinding SSRF protection and per-channel `use_proxy` routing), losslessly remuxes them into a single Faststart `.mp4` (`supports_streaming: true`), and attaches the `<video poster="...">` thumbnail as the video cover.
- **Graceful Fallback**: Live streams (without `#EXT-X-ENDLIST`), encrypted DRM streams (`#EXT-X-KEY` != `NONE`), or streams exceeding 50 MiB fall back cleanly to the poster thumbnail + link so delivery never fails with HTTP 400.

### Route Option: `show_read_original` {#show-read-original}

Every Telegram route (as well as **Debug push** / MCP `configure_route` and `test_push_feed_entry`) exposes a **`show_read_original`** toggle (enabled / `true` by default):
- **`true` (default)**: Shows the `"Read original"` / `"阅读原文"` inline button in `RichMessage` and `CompactCard`, and the trailing `Link` / `链接` line in `MediaMode`.
- **`false`**: Hides the outbound button in `RichMessage` and `CompactCard` (keeping article titles clean plain foreground text). In **`MediaMode`**, switches to **strict pure-media delivery**—omitting the entire caption (author, opening sentence, and link), silently skipping text-only entries with zero media, and moving all-failed media batches to `dead_letter` instead of emitting degraded link text.

::: tip Try a Mode Before Saving
In the **Feed Preview** modal, the **Debug push** bar sends a real item to a Telegram destination with the chosen mode, link preview, `show_read_original`, language, and timezone without touching the queue. See [Debug Push](/channels/pacing-and-quotas#debug-push-from-the-feed-preview).
:::

---

## 3. Self-Hosted Local Bot API Server (`2000 MiB`) & SSRF Validation {#self-hosted-local-bot-api-server}

When `api_base_url` points to a self-hosted `tdlib/telegram-bot-api` instance started with `--local`, FeedCourier **automatically detects `--local` mode** during **Verify Account** (displaying a green **`Local Bot API (2000 MiB)`** badge on the channel card) and unlocks `2000 MiB` streaming uploads, `1950 MiB` media-group batching, `200 MiB` static-artwork downscaling, and `200 MiB` HLS remuxing—while automatically keeping reverse proxies forwarding to `api.telegram.org` at the safe `50 MiB` ceiling. For a ready-to-copy Docker Compose sidecar setup, see **[Advanced Deployment — Local Bot API Server](/guide/advanced-deployment)**.

**All** Telegram Bot API requests—both to the official `https://api.telegram.org` endpoint and to any custom `api_base_url` (including self-hosted Local Bot API servers)—enforce connect-time `SsrfPolicy` DNS IP validation (sharing the hot-reloadable `SSRF_ALLOWLIST`) with automatic HTTP redirects disabled. In addition:

- `api_base_url` only allows `http://` or `https://` schemes and rejects embedded userinfo (`user:pass@`), query strings (`?…`), or fragments (`#…`).
- Account creation, updates, and capability probes blocked by SSRF policy return HTTP `403` (`ssrf_blocked`).

::: warning Upgrade Note for Existing Local Bot API Servers
Existing internal or private-network Local Bot API endpoints configured prior to `v0.2.0` are **not** automatically allowlisted. If your `api_base_url` points to localhost, a Docker bridge service, or an RFC 1918 private network (for example, `http://telegram-bot-api.internal:8081`), you must explicitly add its hostname or IP/CIDR to [`SSRF_ALLOWLIST`](/guide/configuration#allowing-trusted-internal-services-ssrf-allowlist) via environment variable or under **Settings** so outbound connections are permitted.
:::

---

## Technical Details

For the target Telegram Bot API protocol version, `telegram-rich 0.0.2` normalization rules, media relay concurrency limits, and batch checkpoint internals, see [Channel Protocols & Delivery](/reference/channel-protocols).
