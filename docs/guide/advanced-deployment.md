---
description: "Advanced self-hosted deployment patterns for FeedCourier, starting with a sidecar Telegram Local Bot API Server (--local) to unlock 2000 MiB large-media delivery with constant-memory disk streaming."
---

# Advanced Deployment

The default single-container setup in [Quick Start](/guide/quick-start) covers most RSS, email, Telegram, Notion, and plugin workflows with zero extra dependencies.

This page collects optional **multi-container / advanced deployment patterns** for workloads that need capabilities beyond public cloud API defaults.

---

## Pattern 1: Sidecar Local Telegram Bot API Server (`2000 MiB` Large-Media Delivery)

### What Problem This Solves

Telegram's public cloud Bot API (`https://api.telegram.org`) enforces strict server-side upload ceilings that no bot client can override directly:

| Capability | Official Cloud Bot API (`api.telegram.org`) | Self-Hosted `telegram-bot-api --local` |
| :--- | :--- | :--- |
| **Single Video / Audio / Document upload** | **`50 MiB`** hard cap | **`2000 MiB` (2 GiB)** |
| **Combined `sendMediaGroup` HTTP POST** | **`45 MiB`** (splits large albums into extra messages) | **`1950 MiB`** (keeps up to 10 large items in one album) |
| **High-resolution static artwork download** (e.g. Pixiv originals) | **`50 MiB`** source ceiling | **`200 MiB`** source ceiling (downscaled to `<= 10 MiB` JPEG `Photo` for 9-grid preview; `> 200 MiB`, `> 20:1` strips & animations stream as lossless `Document` up to **`2000 MiB`**) |
| **Pure-Rust `.m3u8` HLS video remux** | **`50 MiB`** | **`200 MiB`** |
| **FeedCourier memory footprint** | In-memory (`<= 16 MiB`) / disk spool (`> 16 MiB`) | **`O(1)` RAM**: payloads `> 16 MiB` spill automatically to `{DATA_DIR}/tmp_media/`, stream directly to multipart upload in `64 KiB` chunks with `30s` outbox lease heartbeats, and auto-delete on completion |

Deploy this sidecar pattern if your feeds deliver:
- Long **videos**, **podcasts / audiobooks**, or **large documents** exceeding `50 MiB`;
- **Ultra-high-resolution artwork** (`> 50 MiB` PNGs, long-strip comics `> 20:1`, or `> 50 MiB` animated GIF/APNG/WebP);
- Multi-image posts whose combined multipart album exceeds `45 MiB` and you want them to stay inside a single album without splitting.

::: info Telegram Core Photo Limit (`10 MiB`) Still Applies
Even with a `--local` Bot API server, Telegram's core MTProto backend enforces **`<= 10 MiB` and `width + height <= 10,000`** on inline previewable **`Photo`** attachments (`sendPhoto` / `InputMediaPhoto`). FeedCourier therefore keeps compressing `10–200 MiB` static images (`ratio <= 20:1`) into high-quality `<= 10 MiB` JPEG `Photo`s so your feeds keep Telegram's clean 9-grid visual preview, while lifting the source download cap to `200 MiB` and streaming `> 20:1` strips, `> 10 MiB` animations, and `> 200 MiB` originals as lossless `Document`s up to **`2000 MiB`**.
:::

---

### Prerequisites: Obtain Telegram `API_ID` & `API_HASH`

The official `tdlib/telegram-bot-api` server connects directly to Telegram's MTProto datacenters on behalf of your bot and requires your own Telegram developer credentials:

1. Sign in at **[https://my.telegram.org](https://my.telegram.org)** with your personal Telegram phone number.
2. Open **API development tools** and create an application (any app title/short name works).
3. Copy your numeric **`api_id`** and hex **`api_hash`**.

---

### Ready-to-Use `docker-compose.yml`

Save the following `docker-compose.yml` (notice that `telegram-bot-api` is **not** exposed to host ports—only `feedcourier` reaches it over the private Compose network, and `SSRF_ALLOWLIST: "telegram-bot-api"` explicitly authorizes that internal hostname through FeedCourier's connect-time SSRF guard):

```yaml
services:
  feedcourier:
    image: elleryhe/feedcourier:latest # or elleryhe/feedcourier:0.3.8
    container_name: feedcourier
    restart: unless-stopped
    ports:
      - "8080:8080"
    volumes:
      - ./data:/data
    environment:
      DATA_DIR: /data
      LISTEN_ADDR: 0.0.0.0:8080
      RETENTION_HOURS: "24"
      TZ: America/Los_Angeles
      # Allow FeedCourier's SSRF guard to connect to the sibling Local Bot API container
      SSRF_ALLOWLIST: "telegram-bot-api"
    depends_on:
      - telegram-bot-api

  telegram-bot-api:
    # Community/third-party Docker build of tdlib/telegram-bot-api (not an official Telegram image)
    image: aiogram/telegram-bot-api:latest
    container_name: telegram-bot-api
    restart: unless-stopped
    environment:
      TELEGRAM_API_ID: "12345678"               # Replace with your api_id from my.telegram.org
      TELEGRAM_API_HASH: "0123456789abcdef..."  # Replace with your api_hash from my.telegram.org
      # Required! Enables `--local` mode (lifts 50 MiB limit to 2000 MiB)
      TELEGRAM_LOCAL: "1"
    volumes:
      - ./tg-bot-api-data:/var/lib/telegram-bot-api
```

::: info Third-Party Docker Image Notice (`aiogram/telegram-bot-api:latest`)
`aiogram/telegram-bot-api:latest` is a **community / third-party maintained Docker build** compiled from the official open-source [`tdlib/telegram-bot-api`](https://github.com/tdlib/telegram-bot-api) repository—it is **not** an official container image published by Telegram. For deployments with stricter supply-chain requirements, consider building the binary or container image directly from [`tdlib/telegram-bot-api`](https://github.com/tdlib/telegram-bot-api) source.
:::

Start both containers:

```bash
docker compose up -d
```

::: tip Migrating an Existing Bot Token from `api.telegram.org`
If your Bot Token was previously active on `https://api.telegram.org`, Telegram recommends calling `logOut` once against the cloud API before switching to a Local Bot API server (this does not delete your bot or its chats):

```bash
curl -s "https://api.telegram.org/bot<YOUR_BOT_TOKEN>/logOut"
```

After `{"ok":true,"result":true}`, wait a few seconds and verify the account in FeedCourier.
:::

---

### Connect & Verify Automatic `2000 MiB` Detection in WebUI

1. Open FeedCourier WebUI → **Channels** → create or edit your **Telegram** channel account.
2. Fill **Bot API Base URL (`api_base_url`)** with:
   ```text
   http://telegram-bot-api:8081
   ```
   *(If you already added other allowlist entries via the WebUI **Settings → Network & Proxy**, make sure `telegram-bot-api` is included in **SSRF Allowlist**.)*
3. Click **Verify Account** (**Test**).
4. FeedCourier automatically probes both `sendRichMessage` and `--local` mode without sending any chat message:
   - When `--local` is active, the verification toast confirms `maxUpload=2000 MiB (Local Bot API)` and the Telegram channel card displays a green **`Local Bot API (2000 MiB)`** badge.
   - Standard reverse proxies forwarding to `https://api.telegram.org` (or `telegram-bot-api` started without `TELEGRAM_LOCAL=1`) are automatically detected as **`50 MiB`** so FeedCourier never sends oversized requests that the upstream would reject.

---

### Troubleshooting

| Symptom | Cause | Fix |
| :--- | :--- | :--- |
| `SSRF blocked` when verifying `http://telegram-bot-api:8081` | FeedCourier blocks private/Docker IPs by default | Add `telegram-bot-api` to `SSRF_ALLOWLIST` (or WebUI **Settings → Network & Proxy → SSRF Allowlist**) |
| Account verifies OK, but **`Local Bot API (2000 MiB)`** badge does not appear | `telegram-bot-api` was started without `--local`, or `api_base_url` proxies to `api.telegram.org` | Ensure `TELEGRAM_LOCAL: "1"` (or `--local` CLI flag) is enabled on `telegram-bot-api`, restart it, and click **Verify Account** again |
| Rich Message shows **Compact Fallback** on `telegram-bot-api` | The pinned `telegram-bot-api` image predates Bot API `10.2+` (`sendRichMessage`) | Pull a newer community `aiogram/telegram-bot-api` image or rebuild from [`tdlib/telegram-bot-api`](https://github.com/tdlib/telegram-bot-api) source (or use `MediaMode` / `CompactCard` routes—`2000 MiB` media uploads work regardless) |
| Upload fails with HTTP `413 Payload Too Large` | An extra Nginx / Caddy proxy sits between FeedCourier and `telegram-bot-api` with a default body limit | Connect FeedCourier directly to `http://telegram-bot-api:8081` over the internal Docker network, or set `client_max_body_size 2100m;` on the proxy |
