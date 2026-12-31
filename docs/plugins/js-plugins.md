---
description: "Install and configure sandboxed in-process JS Plugins in FeedCourier (v0.3.1+) in one click from the WebUI Marketplace — including official Bluesky, ntfy, and Bark channels with zero sidecar containers."
---

# JS Plugins (`Bluesky`, `ntfy`, `Bark` & Custom `.js`)

Starting in **`v0.3.1`**, FeedCourier embeds a **pure-Rust in-process JavaScript sandbox (`boa_engine`)** that runs single-file `plugin.js` extensions directly inside the FeedCourier binary — **zero Docker Compose sidecars, zero extra ports, and zero external Node.js or Python runtimes**.

Administrators can install official channels such as **Bluesky**, **ntfy**, and **Bark** with **one click from the WebUI Plugin Marketplace**, inspect every line of installed script source, or upload custom single-file `.js` plugins.

> [!IMPORTANT]
> JS plugins receive rendered article content (title, summary, sanitized HTML / plain text, and URL) and execute inside an isolated `boa_engine` runtime with no filesystem, shell, or environment-variable access. Only install plugins from trusted repositories or review their source and `allowed_hosts` carefully before confirming installation.

---

## Sandbox & Network Security Boundary

- **Pure-Rust In-Process Sandbox (`boa_engine` Warm Worker Pool)**: Each plugin runs on warm pooled worker threads (`JsWorkerPool`, up to 4 concurrent workers, 30s idle TTL) that compile the ES module once per worker and reuse the Boa `Context`/`Module` pair without access to the local filesystem, environment variables, OS processes, or raw sockets. Between invocations, the host scrubs `FcHostState`, freezes `globalThis.fc` and `globalThis.fc.accountState`, and drops workers immediately on timeout, runtime error, or idle expiry. During blocking `fc.fetch()` / `fc.fetchImageForUpload()` network I/O, the worker releases its Boa CPU semaphore permit so slow HTTP endpoints do not starve other plugins.
- **Explicit `allowed_hosts` + Explicit-Admin `format: "uri"` Policy**: `fc.fetch()` is strictly restricted to:
  1. Public hostnames explicitly declared in the plugin's `meta.allowed_hosts` (for example, `ntfy.sh` or `api.day.app`), which are displayed as security badges on Marketplace cards and in the installation confirmation modal and traverse standard connect-time DNS SSRF protection (`ProtectedHttpClient`).
  2. Exact `(scheme, host, port)` origins from **non-empty `format: "uri"` fields explicitly submitted by an administrator** (such as a self-hosted LAN/Docker `server_url` for `ntfy` or `Bark`), which connect directly without relaxing global `SSRF_ALLOWLIST` for feeds. A `format: "uri"` schema `default` is auto-filled (and pre-filled in WebUI) **only** when its host is a public domain declared in `meta.allowed_hosts` (such as `ntfy.sh` or `api.day.app`), and even then it stays on the standard public SSRF path (`allow_private_origin = false`). Any `default` URL outside `meta.allowed_hosts` is never auto-filled or pre-filled as a value (shown only as a placeholder hint). Additionally, a plugin's `validate()` `normalized_config` cannot introduce a new `format: "uri"` field or alter the `(scheme, host, port)` origin of an existing `format: "uri"` field.
- **Cloud Metadata Hard-Block, Proxy Resolution Boundary & `use_proxy`**:
  - Cloud metadata literal IPs (`169.254.169.254`, `169.254.170.2`, `100.100.100.200`, `fd00:ec2::254`, including IPv4-mapped IPv6/NAT64 forms), unspecified addresses (`0.0.0.0`, `::`), metadata hostnames (`metadata.google.internal`, `metadata.goog`, `instance-data`), and HTTP `3xx` redirects are **unconditionally blocked** on every `fc.fetch()` call (direct or proxied).
  - Direct connections and local-DNS proxies (`socks5://`) also resolve DNS and block metadata IPs before connecting; remote-DNS proxies (`http://`, `https://`, `socks5h://`) enforce hostname and literal-IP checks client-side because DNS resolution occurs on the proxy server.
  - Plugin Channel accounts (`ChannelKind::Plugin`) support the account-level **Use Outbound Proxy** (`use_proxy`) toggle (fail-closed when no global `OUTBOUND_PROXY` is configured).
- **Concurrency Cap, Timeouts & Automatic Circuit Breaker**:
  - JS execution is capped globally at **4 simultaneous sandbox invocations**. Each hook enforces a wall-clock deadline and checks cancellation at every `fc.*` host call (preventing post-timeout HTTP calls), with per-request `fc.fetch()` timeouts clamped to the remaining hook budget.
  - If a JS plugin hits **3 consecutive hook wall-clock execution timeouts** (distinct from waiting for a shared sandbox slot or a shorter per-request `fc.fetch()` `timeoutMs` expiration), an automatic circuit breaker disables the plugin globally and records the reason in `plugins.disabled_reason`, which is displayed as a red **Auto-disabled** alert banner on the Plugins page until an administrator investigates and re-enables it.
  - Note: `boa_engine` 0.22 does not provide an external preemption interrupt for pure-CPU nested loops, so a malicious pure-CPU loop can occupy 1 of the 4 sandbox slots until Boa's own per-loop iteration limit completes.
- **SHA-256 Integrity Verification & Encrypted Credentials**: Marketplace downloads are verified against the SHA-256 checksum recorded in `index.json` before preview or installation. Secret fields declared in `account_schema` / `destination_schema` (`format: "password"` or `x-secret: true`) are encrypted at rest with ChaCha20-Poly1305 (`MasterKey`) and masked in all API responses.

---

## One-Click Installation from the WebUI Marketplace

1. Open **Plugins → Marketplace** in the FeedCourier WebUI.
2. Review the plugin card's description, version, and **`Allowed hosts`** domain pills.
3. Click **Install** (or **Update to vX.Y.Z** when a newer version is available):
   - FeedCourier fetches the versioned `plugin.js` from the registry (`POST /api/v1/plugins/install` with `dry_run: true`), verifies its **SHA-256 checksum**, compiles `export const meta` inside the sandbox, and shows the **Verified SHA-256**, **`Allowed Outbound Hosts`**, and version changelog.
   - Select another version from the dropdown if multiple versions are published.
4. Click **Confirm & Install** to persist the plugin into SQLite and activate it immediately.

---

## Official Channel Quick Starts

### 1. ntfy Push (`ntfy`)

Deliver RSS, Atom, and JSON Feed articles to [`ntfy.sh`](https://ntfy.sh) or your self-hosted ntfy server with configurable topics, priorities, tags, and bearer token authentication.

1. Open **Plugins → Marketplace** → click **Install** on **ntfy Push** → **Confirm & Install**.
2. Open **Channels → New Account** → select **ntfy Push**.
3. Configure the **Account** fields:
   - **Server URL** (`server_url`): `https://ntfy.sh` (or your self-hosted URL, e.g. `https://ntfy.example.com` or `http://ntfy:80` — works out of the box without editing `SSRF_ALLOWLIST`).
   - **Access Token** (`access_token`, optional): Bearer token (`tk_...`) if your topic requires authentication.
   - **Use Outbound Proxy** (optional): Enable if FeedCourier needs your global HTTP/SOCKS5 proxy to reach `ntfy.sh`.
4. Configure the **Initial Destination** fields:
   - **Topic** (`topic`): Your ntfy topic name (for example `feedcourier-alerts`).
   - **Priority** (`priority`, optional) & **Tags** (`tags`, optional).
5. Click **Verify Account** or **Send Test**, then attach the destination to any delivery route.

### 2. Bark Push (`bark`)

Deliver clean iOS / macOS push notifications via [`api.day.app`](https://bark.day.app/) or a self-hosted Bark server, formatted with a **Telegram Compact Card-style summary layout** (concise excerpt, feed source attribution, and tap-to-open article URL) and automatic UTF-8 byte-budget truncation for APNs payload limits.

1. Open **Plugins → Marketplace** → click **Install** on **Bark Push** → **Confirm & Install**.
2. Open **Channels → New Account** → select **Bark Push**.
3. Configure the **Account** fields:
   - **Server URL** (`server_url`): `https://api.day.app` (or your self-hosted Bark server URL — works directly for LAN/Docker servers without editing `SSRF_ALLOWLIST`).
   - **Use Outbound Proxy** (optional): Enable if FeedCourier reaches `api.day.app` through your global outbound proxy.
4. Configure the **Initial Destination** fields:
   - **Device Key** (`device_key`): Your Bark device key (stored encrypted with ChaCha20-Poly1305 and masked in API responses).
   - Optional notification options such as **Group**, **Sound**, **Level**, or **Icon**.
5. Click **Send Test** to verify delivery on your Apple device, then bind the destination in **Routes**.

### 3. Bluesky (`bluesky`, `min_core: 0.3.8`)

Publish RSS, Atom, and JSON Feed entries directly to **[Bluesky](https://bsky.app/)** (`https://bsky.social` or any self-hosted AT Protocol PDS) with the embedded official **`@atproto/api` RichText** facet parser (links, `#hashtags`, `$cashtags`, and `@mentions` with cached DID lookup), 300-grapheme editorial truncation, smart embed selection (up to 4 auto-compressed images with `aspectRatio` or an external link preview card), encrypted session token reuse/refresh, and safe write-budget rate limits.

1. Open **Plugins → Marketplace** → click **Install** on **Bluesky** → **Confirm & Install**.
2. Open **Channels → New Account** → select **Bluesky**.
   - FeedCourier automatically pre-fills safe Bluesky rate limits (`min_interval_secs: 2`, `hourly_quota: 1500`, `daily_quota: 10500`) to stay comfortably within Bluesky's point-based write cap (`5,000 points/hr`, `35,000 points/day`, `3 points/post`).
3. Configure the **Account** fields:
   - **PDS Service URL** (`service_url`): `https://bsky.social` (or your self-hosted PDS base URL).
   - **Handle or DID** (`identifier`): Your Bluesky handle (e.g. `alice.bsky.social`) or `did:plc:...`.
   - **App Password** (`app_password`): Generate a dedicated App Password in Bluesky Settings → Privacy and Security → App Passwords (stored encrypted with ChaCha20-Poly1305).
4. Configure the **Initial Destination** fields:
   - **Embed Mode** (`embed_mode`): `auto` (default: uploads up to 4 body images and keeps the article URL clickable in text, or builds an external preview card when no images exist), `images_only`, `external_card`, or `none`.
   - **Resolve `@mentions`** (`resolve_mentions`), **Append Article Link** (`append_link`), optional **Default Hashtags** (`default_hashtags`), and optional **Language Tags Override** (`langs_override`).
5. Click **Verify Account** (warms and caches the encrypted session token so the first post reuses it without an extra login), then bind the destination in **Routes**.

---

## Importing a Custom Single-File `.js` Plugin

For private webhooks, internal gateways, or local development without publishing to the public registry:

1. Open **Plugins** and click **Import Custom Plugin (.js)** in the top-right header.
2. Either click **Choose .js File** to upload a local `plugin.js` / `.mjs` file, or paste the ES module source directly into the monospace editor.
3. Click **Preview & Validate** (`POST /api/v1/plugins/upload` with `dry_run: true`) to compile the script inside `boa_engine` and inspect its extracted `meta`, `script_sha256`, `allowed_hosts`, and core compatibility.
4. If the plugin ID is already installed and you want to upgrade it in place, check **Overwrite if plugin ID is already installed**.
5. Click **Confirm & Install**. Custom-imported plugins carry a **`Custom`** badge alongside their runtime badge.

---

## Lifecycle Operations

- **View Source**: Click **View Source** (`GET /api/v1/plugins/{id}/source`) on any installed JS plugin card or detail page to audit the exact stored `plugin.js` script and its verified SHA-256 digest at any time.
- **One-Click Updates, Version Switching & Custom-Overwrite Guard**: When a newer version appears in the Marketplace index, installed cards show an **Update to vX.Y.Z** button. Upgrading updates the stored script and synced schemas in place while preserving existing channel accounts, destinations, and routes. If the plugin ID is currently installed from a **Custom** upload (`source: "custom"`), Marketplace installation returns **`409 Conflict`** unless explicitly confirmed (`replace_custom: true` via the red confirmation warning in the WebUI).
- **Disable / Pause & Auto-Disable Recovery**: Toggling a channel plugin off defers pending outbox tasks cleanly (`status = 'deferred'`) without consuming retry attempts or dead-lettering them. Plugins tripped by the 3-consecutive-timeout circuit breaker display an **Auto-disabled** alert banner (`disabled_reason`); manually re-enabling the plugin clears `disabled_reason` and resets the timeout counter.
- **Safe Uninstall**: Uninstalling a plugin still referenced by channels or routes returns **`409 Conflict`** listing all referencing channels and routes, requiring explicit `?cascade=true` confirmation.
