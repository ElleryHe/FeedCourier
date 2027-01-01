---
description: "FeedCourier 进阶自托管部署方案，涵盖挂载自建 Telegram Local Bot API Server（--local）突破 50 MiB 限制至 2000 MiB 大体积媒体流式投递等实战配置。"
---

# 进阶部署

[快速开始](/zh/guide/quick-start) 中的单容器部署已能覆盖绝大多数 RSS、邮件、Telegram、Notion 与插件推送场景，无需任何额外依赖。

本页收录面向特定高阶需求的**多容器 / 进阶部署方案**，你可以按需选用。

---

## 方案一：挂载自建 Telegram Local Bot API Server（突破 `50 MiB` 限制至 `2000 MiB`）

### 实际解决的问题

Telegram 官方云端接口（`https://api.telegram.org`）在服务端硬性限制了机器人上传体积，任何 Bot 客户端都无法直接绕过；而通过挂载官方的 **`telegram-bot-api --local`** 伴随容器，FeedCourier 可**自动识别**通道的 `2000 MiB` 大文件能力并无缝切换流式传输：

| 能力维度 | 官方云端接口（`api.telegram.org`） | 自建 `telegram-bot-api --local` |
| :--- | :--- | :--- |
| **单个视频 / 音频 / 文档上传上限** | **`50 MiB`**（云端硬限制） | **`2000 MiB`（2 GiB）** |
| **单次 `sendMediaGroup` 相册体量上限** | **`45 MiB`**（超限时自动拆成多条发送） | **`1950 MiB`**（10 张高清大图/视频稳稳留在同一条相册内） |
| **高清静态原图拉取上限**（如 Pixiv 原图） | **`50 MiB`** | **`200 MiB`**（合规长宽比仍压为 `<= 10 MiB` 高质量 JPEG 保留九宫格预览；超过 `200 MiB`、`> 20:1` 超长条漫与动图直接无损 `Document` 流式上传至 **`2000 MiB`**） |
| **纯 Rust `.m3u8` HLS 视频无损封装上限** | **`50 MiB`** | **`200 MiB`** |
| **FeedCourier 内存占用** | `<= 16 MiB` 内存处理 / `> 16 MiB` 磁盘流式 | **`O(1)` 恒定内存**：超过 `16 MiB` 的文件自动落盘至 `{DATA_DIR}/tmp_media/`，按 `64 KiB` 分块直传、每 `30s` 自动续期任务租约，传完立即自动清理临时文件 |

当你订阅的内容存在以下场景时，推荐启用此方案：
- 推送超过 `50 MiB` 的**长视频、播客音频或大体积文档附件**；
- 订阅包含 **`> 50 MiB` 超高清插画原图（如 Pixiv）、超长条漫或大体积动图** 的媒体源；
- 单条新闻的多张大图合计超过 `45 MiB`，希望尽量合并在同一个媒体组相册中发送、减少拆分。

::: info 关于 Telegram 核心协议的 `10 MiB` 预览图限制
即便启用了 `--local`（`2000 MiB`），Telegram 底层 MTProto 服务端对**九宫格预览图（`Photo`）**依然强制要求单张 **`<= 10 MiB` 且 `宽 + 高 <= 10,000`**。因此 FeedCourier 在 `2000 MiB` 模式下仍优先保证九宫格大图观感：将 `10–200 MiB` 的常规静态大图在内存安全边界内等比缩放并转码为 `<= 10 MiB` 高质量 JPEG `Photo`，同时解除原有 `50 MiB` 拉取上限与 `45 MiB` 相册拆分上限，并将 `> 20:1` 超长条漫、`> 10 MiB` 动图以及 `> 200 MiB` 超大原图以无损 `Document` 文件流式上传（上限 **`2000 MiB`**）。
:::

---

### 前置准备：申请 Telegram `API_ID` 与 `API_HASH`

官方 `tdlib/telegram-bot-api` 服务会代替你的机器人直连 Telegram MTProto 数据中心，需要一组 Telegram 开发者凭据：

1. 使用你的个人 Telegram 手机号登录 **[https://my.telegram.org](https://my.telegram.org)**；
2. 进入 **API development tools**，创建一个应用（标题与简称任意填写即可）；
3. 记录页面给出的纯数字 **`api_id`** 与十六进制 **`api_hash`**。

---

### 完整 `docker-compose.yml` 示例

以下配置直接可复用：`telegram-bot-api` **不向宿主机暴露公网端口**，仅通过 Compose 内网供 `feedcourier` 访问；同时预先配置了 `SSRF_ALLOWLIST: "telegram-bot-api"`，让 FeedCourier 的连接期 SSRF 防护显式放行该伴随容器主机名：

```yaml
services:
  feedcourier:
    image: elleryhe/feedcourier:latest # 或锁定版本 elleryhe/feedcourier:0.3.8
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
      TZ: Asia/Shanghai
      # 显式放行内网伴随容器主机名，通过 FeedCourier 连接期 SSRF 校验
      SSRF_ALLOWLIST: "telegram-bot-api"
    depends_on:
      - telegram-bot-api

  telegram-bot-api:
    # 第三方社区维护镜像（基于 tdlib/telegram-bot-api 官方开源代码构建，并非 Telegram 官方镜像）
    image: aiogram/telegram-bot-api:latest
    container_name: telegram-bot-api
    restart: unless-stopped
    environment:
      TELEGRAM_API_ID: "12345678"               # 替换为 my.telegram.org 获取的 api_id
      TELEGRAM_API_HASH: "0123456789abcdef..."  # 替换为 my.telegram.org 获取的 api_hash
      # 必填！开启 --local 模式，将上传上限从 50 MiB 解锁至 2000 MiB
      TELEGRAM_LOCAL: "1"
    volumes:
      - ./tg-bot-api-data:/var/lib/telegram-bot-api
```

::: info 关于 `aiogram/telegram-bot-api:latest` 镜像来源说明
`aiogram/telegram-bot-api:latest` 是由**第三方社区维护的 Docker 构建镜像**（基于 Telegram 官方开源的 [`tdlib/telegram-bot-api`](https://github.com/tdlib/telegram-bot-api) 源码打包），**并非 Telegram 官方发布的镜像**。如果您的部署环境对容器供应链可信度有更高要求，建议直接从 [`tdlib/telegram-bot-api`](https://github.com/tdlib/telegram-bot-api) 官方源码仓库自行编译构建。
:::

启动服务：

```bash
docker compose up -d
```

::: tip 若该 Bot Token 之前已在官方 `api.telegram.org` 使用过
Telegram 官方建议在切换至自建 Local Bot API Server 前，先对云端 API 执行一次 `logOut`（不会删除机器人或其已加入的群组/频道）：

```bash
curl -s "https://api.telegram.org/bot<你的_BOT_TOKEN>/logOut"
```

返回 `{"ok":true,"result":true}` 后等待几秒，再在 FeedCourier 中验证账号即可顺利接管。
:::

---

### 在 WebUI 中接入并验证自动识别

1. 打开 FeedCourier WebUI → **Channels** → 新建或编辑 **Telegram** 渠道账号；
2. 将 **自定义 Bot API 地址（`api_base_url`）** 填写为：
   ```text
   http://telegram-bot-api:8081
   ```
   *（若你此前已在 WebUI **Settings → 网络与代理** 手动保存过 `SSRF 白名单`，请确保其中也包含 `telegram-bot-api`。）*
3. 点击 **验证账号（Test）**；
4. FeedCourier 会以零副作用方式自动探测 `sendRichMessage` 与 `--local` 能力（不会向任何群组发消息）：
   - 探测到 `--local` 后，提示信息会显示 `maxUpload=2000 MiB (Local Bot API)`，且渠道卡片上会出现绿色的 **`本地大文件 (2000 MiB)`** 能力徽章；
   - 若填写的是指向 `api.telegram.org` 的 Cloudflare Worker / Nginx 反代，或未开启 `TELEGRAM_LOCAL=1` 的自建节点，系统会自动识别为 **`50 MiB`**，不会误发超限大文件。

---

### 常见问题排查

| 现象 | 原因 | 解决方法 |
| :--- | :--- | :--- |
| 验证 `http://telegram-bot-api:8081` 报 `SSRF blocked` | FeedCourier 默认拦截内网与 Docker 桥接网段 | 将 `telegram-bot-api` 加入 `SSRF_ALLOWLIST`（或在 WebUI **Settings → 网络与代理 → SSRF 白名单** 补充） |
| 账号验证通过，但未显示 **`本地大文件 (2000 MiB)`** 徽章 | `telegram-bot-api` 未开启 `--local`，或地址实际反代至官方 `api.telegram.org` | 确认容器环境变量已设 `TELEGRAM_LOCAL: "1"`（或启动参数带 `--local`），重启后重新点击**验证账号** |
| 渠道提示 **富文本不支持（自动回退快讯模式）** | 所拉取的 `telegram-bot-api` 镜像版本低于 Bot API `10.2` | 更新至最新版第三方 `aiogram/telegram-bot-api` 镜像或从 [`tdlib/telegram-bot-api`](https://github.com/tdlib/telegram-bot-api) 源码重新编译（或使用媒体模式/快讯模式，不影响 `2000 MiB` 大文件上传） |
| 大文件上传报 HTTP `413 Payload Too Large` | FeedCourier 与 `telegram-bot-api` 之间额外经过了带默认请求体限制的 Nginx / Caddy 反代 | 优先让 FeedCourier 通过 Docker 内网直连 `http://telegram-bot-api:8081`，或在中间反代显式配置 `client_max_body_size 2100m;` |
