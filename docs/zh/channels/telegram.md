---
description: "配置 FeedCourier Telegram 投递通道：单个 Bot 账号挂载多个私聊、群组、超级群组话题与频道目的地，支持富文本、快讯与媒体模式、纯 Rust .m3u8 HLS 视频无损封装与 show_read_original 控制。"
---

# Telegram

Telegram 通道支持将订阅文章推送到**个人私聊**、**普通群组**、**开启话题（Topics）的超级群组指定话题**以及**频道（Channel）**。在双层通道模型下，你只需添加一次 **Telegram Bot 账号**，即可在其下挂载多个不同的会话**目的地**；每条路由指向具体目的地后，可独立选择**富文本模式**、**快讯模式**或**媒体模式**，以及独立的投递语言与路由时区。

---

## 1. 获取凭据与会话 ID

### 第一步：通过 `@BotFather` 创建机器人并获取 `bot_token`

1. 在 Telegram 中打开 [@BotFather](https://t.me/BotFather)，发送 `/newbot` 命令。
2. 按提示设置机器人的显示名称和以 `bot` 结尾的用户名。
3. 创建成功后，`@BotFather` 会返回形如 `123456789:AAH...` 的 **`bot_token`**，请妥善保存。

### 第二步：将机器人加入目标会话并获取 `chat_id`

根据你希望接收推送的目标位置，完成对应设置（同一 Bot 可加入多个不同群组、频道或话题作为多个目的地）：

- **推送到个人私聊**：
  1. 在 Telegram 中搜索你的机器人并点击 **Start** 发送任意一条消息；
  2. 填写你自己的 Telegram 数字 User ID 作为 `chat_id`（可通过 `@userinfobot` 查询，或调用 `https://api.telegram.org/bot<TOKEN>/getUpdates` 查看返回结果中的 `chat.id`）。
- **推送到公开频道或公开群组**：
  1. 将机器人添加为频道或群组成员（如果是频道，需要授予机器人“发布消息 / Post Messages”管理员权限）；
  2. `chat_id` 可直接填写带 `@` 的公开用户名（例如 `@my_tech_channel`）。
- **推送到私密频道或私密群组**：
  1. 将机器人添加进频道或群组（频道需授予发布消息权限）；
  2. `chat_id` 填写以 `-100` 开头的数字 ID（例如 `-1001234567890`）。你可以通过将该频道/群组的一条消息转发给查询机器人，或在群内发送一条消息后查询 `getUpdates` 接口获取该 ID。
- **推送到超级群组的指定话题（Topic）**：
  1. 如果目标群组开启了多话题（Topics）功能，除了填写群组的 `chat_id`（`-100...`）外，还可以填写目标话题的整数 ID（**`message_thread_id`**）；
  2. 在 Telegram 桌面端或移动端复制该话题内的任意一条消息链接（形如 `https://t.me/c/1234567890/42/108`），中间代表话题编号的数字（如 `42`）即为 `message_thread_id`。

---

## 2. 在 WebUI 中配置 Bot 账号与目的地

进入 WebUI **Channels → New Channel → Telegram**，配置机器人账号并添加首个目的地（创建后可随时在同一 Bot 账号下继续添加更多会话或话题目的地）。

### Telegram 账号（Bot）字段

| 字段名 | 必填 | 默认值 | 说明 |
| :--- | :---: | :--- | :--- |
| `name` | 否 | *自动获取* | 账号显示名称。留空时自动调用 Telegram `getMe` 获取机器人的 `@username`。 |
| `bot_token` | 是 | — | 从 `@BotFather` 获取的机器人令牌（加密保存在数据库中，WebUI 仅展示脱敏提示）。 |
| `api_base_url` | 否 | `null` | 自定义 Bot API 服务地址（留空默认使用官方 `https://api.telegram.org`）。仅允许不含 userinfo、查询参数（query）或片段（fragment）的 `http://` / `https://` URL，且所有请求均强制执行连接期 `SsrfPolicy` 校验。 |

### Telegram 目的地字段（单 Bot 可添加多个）

| 字段名 | 必填 | 默认值 | 说明 |
| :--- | :---: | :--- | :--- |
| `name` | 否 | *自动获取* | 目的地备注名。留空时自动调用 Telegram `getChat` 获取群组、频道或对话标题。 |
| `chat_id` | 是 | — | 目标私聊 ID、群组 ID（`-100...`）或公开频道用户名（`@...`）。 |
| `message_thread_id` | 否 | `null` | 超级群组下的指定话题（Topic）整数 ID。留空则发送到默认主聊天流。 |
| `enabled` | 否 | `true` | 独立控制该群组/话题的启用或停用状态，不影响同一 Bot 下的其他目的地。 |

### 账号测试、目的地测试与共享限流

- **测试账号**：调用 `getMe` 验证 Token 并探测服务端是否支持 `sendRichMessage`，不会向任何群组发消息。
- **测试目的地**：向指定群组、频道或话题发送一条测试消息（使用当前 WebUI 语言）。
- **共享速率与配额**：同一 Bot 账号下的全部目的地自动共享 `min_interval_secs`、逐条随机抖动、`hourly_quota`、`daily_quota`、`use_proxy` 以及 Telegram `429 retry_after` 冷却。详见[发送频率、配额与过滤](/zh/channels/pacing-and-quotas)。

---

## 3. 三种路由投递模式及选择建议

在 **Routes** 页面创建或编辑指向 Telegram 目的地的路由时，可以在路由选项（`telegram_mode`）中选择以下三种投递模式之一：

| 模式名称 | 配置值 | 展示内容与特点 | 适用场景 |
| :--- | :--- | :--- | :--- |
| **富文本模式**（默认） | `rich_message` | 基于 `telegram-rich 0.0.2` 排版：纯白 `h4` 标题、原生灰字 `<footer>` 元信息、`<hr>` 分隔线、正文标题自动降级（`offset=4`）、连续多图自动合并为拼贴/幻灯片、原生 `.m3u8` HLS 视频无损封装上传，并保留列表、紧凑表格、可折叠引用与代码块，文末可选“阅读原文”按钮。 | 博客长文、技术文章、深度报道等需要完整排版的订阅源。 |
| **快讯模式** | `compact_card` | 采用清爽直排编辑卡片布局：顶部加粗标题 + 自然结构化段落（`\n\n`）与 `• ` 列表摘要（上限 `<= 500` UTF-16 代码单元、按句/词边界截断）+ 底部斜体「来源 · 作者 · 时间」+ 可选原生内联“阅读原文”按钮，并支持网页链接预览开关（`link_preview`）。 | 高频新闻快讯、GitHub Releases 更新、状态通知或群组简要提醒。 |
| **媒体模式** | `media_mode` | 提取文章中的图片、视频（含 `.m3u8` HLS 点播视频与封面）或音频附件，搭配简短说明发送。 | 摄影、插画、漫画、社交媒体动态、播客或视频订阅源。 |

### 各模式补充说明

- **富文本模式（`rich_message`）**：
  - **克制的层次化排版**：文章主标题采用无超链接的纯白 **`<h4>`**（避免 `<h1>`–`<h3>` 字号过大及满屏蓝字刺眼）；标题下方通过 Telegram 原生小号灰字 `<footer>` 展示「来源 · 作者 · 按路由时区格式化的紧凑发布时间（如 `2026-11-08 11:00`）」；头部与正文之间以 `<hr>` 分隔线区隔，底部附可选的全宽“阅读原文”胶囊按钮（由 `show_read_original` 控制）。
  - **正文标题自动降级、连图合并与 `.m3u8` 原生视频**：借助 `telegram-rich 0.0.2`，正文内标题统一偏移 4 级降级（`h1→h5`、`h2+→h6`）；正文中连续出现的 2 张及以上图片会自动合并为 Telegram **拼贴（collage）**，超出拼贴数量上限时自动切换为**幻灯片（slideshow）**；正文内嵌的 VOD `.m3u8` HLS 视频会自动经纯 Rust 无损封装为 Faststart `.mp4`，通过 `tg://video?id=...` 多部分附件连同 `<video poster="...">` 封面原生上传。
  - **超长截断与旧服务端降级**：当文章超过单条消息长度上限时，会在段落边界处自动截断并提示前往原文阅读。若 `api_base_url` 指向不支持 `sendRichMessage` 的旧版自建 Local Bot API Server，系统检测后会自动回退为**快讯模式**完成发送。
- **快讯模式（`compact_card`）**：
  - **清爽直排编辑卡片布局**：顶部为加粗文章标题，下方直接呈现自然换段（`\n\n`）与 `• ` 列表项组成的结构化正文摘要（不再套用外层引用块；上限 `<= 500` UTF-16 代码单元、按句/词边界优雅截断；自动剥离 `<video>`/`<audio>` 浏览器回退提示文案；自动去重与标题相同或以标题开头的前缀段落），底部以斜体展示「来源 · 作者 · 紧凑本地时间」，并按 `show_read_original` 附带原生内联 URL 按钮（“阅读原文” / “Read original”）。
  - **无痕防误解析与链接预览**：逐行插入不可见零宽非连接符（`\u{200C}`），自动抑制摘要中 `/命令`、`@包名` 以及 `README.md`、`sku.go` 等文件名被 Telegram 误标蓝（真实 `http(s)://` 链接与段落换行不受影响）；可在路由设置中通过 `link_preview` 决定是否展开原链接网页预览卡片。
- **媒体模式（`media_mode`）**：
  - **精简文案（3 行）与严格纯媒体模式**：开启 `show_read_original`（默认 `true`）时，媒体下方附带精简三行说明——第一行为作者名称（无作者时显示订阅源名称），第二行为提取出的正文第一句话，第三行为指向原文的 **`链接`**（英文环境下显示 **`Link`**，由路由的投递语言决定）；若文章无媒体附件，则回退发送同样格式的 HTML 文本消息。**取消勾选 `show_read_original`（`false`）时**，媒体模式将切换为**严格纯媒体模式**：仅发送纯媒体本身（不含作者名、截取首句与原文链接），遇到 0 媒体纯文本文章自动静默跳过（标记已投递且零请求），失败媒体不降级发送文字链接（整篇全部失败时进入 `dead_letter`）。
  - **多图自动分批与 Reply 回复首条归组**：当单篇文章因媒体数超过 10 项、同批混有不兼容类型（如普通 `Photo` 混排 `> 20:1` 超长条漫 `Document`）、多部分体量拆分（官方接口按 `<= 45 MiB` 拆分，自建 `--local` 节点自动放宽至 `<= 1950 MiB`）或溢出降级外链而拆分为多条消息时，首条消息保持精简文案正常发出，**所有后续拆分相册、单文件与溢出链接均自动以首条消息的 Reply（`reply_parameters` + `allow_sending_without_reply: true`）发出**——既保留后续纯图相册干净无底栏气泡，又能在聊天流中一眼识别归属并点击跳回首条（跨 `429` 断点续传同样生效）。
  - **智能 URL 优先、混合磁盘流式缓冲与自动转码兜底**：图片与音频默认优先由 Telegram 直接拉取外链（遇已知超过 Telegram `5 MiB` 图片 / `20 MiB` 非图片 URL 上限或触发过拉取失败的域名时自动记录 6 小时旁路缓存，后续直接本地拉取）。本地回退按源域名串行拉取（同源最多 1 路活跃连接，避免 `i.pixiv.re` 等反代触发单 IP 并发限速，同时不同源域名保留每批 3 并发 / 全局 4 并发），采用 **30 秒分块空闲超时 + 按体积自适应总超时（180s–3600s）+ 每 30 秒租约续期心跳** 与单图自动重试 1 次；`<= 16 MiB` 媒体走纯内存零盘耗，超过 `16 MiB`（官方上限 **`50 MiB`**，自建 `telegram-bot-api --local` 自动识别放宽至 **`2000 MiB`**）则自动落盘 `{DATA_DIR}/tmp_media/` 临时文件并通过文件 `Seek` 提取 MP4 宽高/时长，按 `64 KiB` 分块流式直传且用完即删，全程恒定低内存。遇到超时 / `429` / `5xx` 等瞬时故障时自动触发整批任务退避重试，避免发出“1 张图 + 一堆链接”的残缺相册，仅永久错误或达到最终重试上限时才降级为链接并标记「已投递（含告警）」。对于 `> 10 MiB` 或宽高和 `> 10,000` 的静态大图（长宽比 `<= 20:1`，官方拉取上限 `50 MiB`、`--local` 模式放宽至 `200 MiB`），系统在内存安全边界内自动等比缩放并转码为高质量 JPEG（`<= 10 MiB`，透明通道白底合成）以保留九宫格预览；长宽比 `> 20:1` 的超长条漫、`> 10 MiB` 动图及 `> 200 MiB` 超大原图则自动以无损 `Document` 文件流式上传（上限 `50 MiB` / `--local` **`2000 MiB`**）。普通 MP4 视频及无明确后缀的 `<enclosure>` 附件会自动嗅探魔数与旋转矩阵校正后的宽高/时长，携带 `supports_streaming: true` 与可选 `<video poster="...">` 封面上传，确保在 Telegram 内直接在线播放。
  - **突破 50 MiB 限制（最高 `2000 MiB`）**：如需投递大于 `50 MiB` 的视频、播客或超高清原图，在 `api_base_url` 中对接自建 `telegram-bot-api --local` 即可由 FeedCourier **自动探测识别**并展示「本地大文件 (2000 MiB)」徽章；完整一键部署方式详见 **[进阶部署 — 挂载 Local Bot API Server](/zh/guide/advanced-deployment)**。

### 纯 Rust 原生 HLS（`.m3u8`）视频支持 {#native-hls-video}

自 `v0.3.3` 起，FeedCourier 在 **`rich_message`** 与 **`media_mode`** 中均内置**零 `ffmpeg` 外部依赖**的纯 Rust HLS（`.m3u8`）点播视频封装管线：
- 自动识别主清单（Master Playlist）与媒体清单（Media Playlist），兼容 Bluesky `<video poster="..."><source src="...playlist.m3u8" type="application/x-mpegURL">` 以及无后缀但返回 `#EXTM3U` 内容的视频链接；
- 在 Telegram **50 MiB** 单文件上传上限内自动择优选择 H.264/AAC 分辨率档位（优先 `1080p`/`720p`，超出体积预算时自动降档至 `360p` 等低码率档位）；
- 全部清单与 **MPEG-TS（`.ts`）** 或 **CMAF fMP4（`.m4s`）** 分片拉取均强制经过 `ProtectedHttpClient`（完整保留连接期 DNS 防重绑定 SSRF 校验与账号级 `use_proxy` 代理路由），在内存中无损封装为 Faststart `.mp4`（`supports_streaming: true`），并将 `<video poster="...">` 附加为视频封面；
- **优雅降级**：面对直播流（缺少 `#EXT-X-ENDLIST`）、DRM 加密流（`#EXT-X-KEY` 不为 `NONE`）或超过 50 MiB 的超长视频，自动降级为封面图 + 原文/视频链接，绝不导致整条推送报错 `HTTP 400`。

### 路由选项：`show_read_original` {#show-read-original}

每条 Telegram 路由（以及**调试推送**、MCP `configure_route` 与 `test_push_feed_entry`）均提供 **`show_read_original`** 开关（默认开启 `true`）：
- **`true`（默认）**：在 `rich_message` 与 `compact_card` 中显示底部「阅读原文」/「Read original」按钮，在 `media_mode` 末行显示「链接」/「Link」；
- **`false`**：隐藏 `rich_message` 与 `compact_card` 中的外链按钮（保持标题为简洁纯文本）；在 **`media_mode`** 中切换为**严格纯媒体模式**——去除全部说明文字（不含作者、首句与链接），静默跳过无媒体文章，且媒体全部失败时不发送降级文本而转入 `dead_letter`。

> [!TIP]
> 想在保存路由前试看某种模式的效果？在**订阅源预览**窗口的 **Debug push** 栏选择 Telegram 目的地、模式、链接预览、`show_read_original`、语言与可选时区，即可把真实条目推送过去，且不会影响队列。参见[调试推送](/zh/channels/pacing-and-quotas#debug-push-from-the-feed-preview)。

---

## 4. 自建 Local Bot API Server 与 SSRF 校验 {#self-hosted-local-bot-api-server}

**所有** Telegram Bot API 请求（包括官方 `https://api.telegram.org` 以及自定义的 `api_base_url` / 自建 Local Bot API Server）均强制经过连接期 `SsrfPolicy` DNS IP 校验（共享可热更新的 `SSRF_ALLOWLIST`），并禁用自动 HTTP 重定向：

- `api_base_url` 仅允许 `http://` 或 `https://` 协议，禁止携带 userinfo（`user:pass@`）、查询字符串（`?…`）或片段（`#…`）；
- 创建、编辑或探测 Telegram 账号时，若目标地址被 SSRF 策略拦截，服务端将返回 HTTP `403`（`ssrf_blocked`）。

> [!WARNING]
> **升级注意：存量内网 Local Bot API 不会自动放行**
> 从 `v0.1.x` 升级至 `v0.2.0` 后，已配置的内网/私网 Local Bot API 地址**不会**被自动加入白名单。如果你的 `api_base_url` 指向环回地址、Docker 内部服务或私网地址（例如 `http://telegram-bot-api.internal:8081`），请务必通过环境变量或 WebUI **Settings** 将其主机名或 IP/CIDR 手动添加到 [`SSRF_ALLOWLIST`](/zh/guide/configuration#allowing-trusted-internal-services-ssrf-allowlist)。

---

## 延伸阅读

- 关于底层 Bot API 协议适配、`telegram-rich 0.0.2` 转换选项、长度与块数截断规则、防盗链流式上传限制以及分批发送断点恢复的技术细节，请参阅架构手册中的 [通道协议与投递实现](/zh/reference/channel-protocols)。
