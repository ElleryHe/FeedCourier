---
description: "FeedCourier 系统架构总览：模块划分、四级 SHA-256 指纹去重、SQLite WAL 读写双连接池、正文垃圾回收、发件箱租约调度状态机、合并时间顺序领取、路由时间窗口与全局队列暂停。"
---

# 系统架构总览

本文说明 FeedCourier 后端的核心模块划分、数据流向、四级 SHA-256 指纹去重、SQLite WAL 读写双连接池与 `NOT EXISTS` 载荷垃圾回收，以及基于租约（`lease_until`）与共享凭据组（`credential_group_key`）的发件箱调度状态机。

关于下游通道协议细节与安全隔离机制，请分别参阅：
- [通道协议与投递实现](/zh/reference/channel-protocols)
- [安全与防注入机制](/zh/reference/security)

---

## 1. 模块划分与数据流图

FeedCourier 运行于单个 Rust 进程内，主要由五个核心组件协同工作：
- **`ProtectedHttpClient`（`src/net/`）**：在 DNS 解析与 TCP 连接阶段执行防 SSRF 校验，支持逐跳重定向校验（最多 5 跳）、响应流字节上限控制及可选全局出站代理。
- **`IngestEngine`（`src/ingest/`）**：执行订阅源拉取（支持 `ETag` / `Last-Modified` 条件请求）、按需 `dom_smoothie` Readability 全文提取、`ammonia` HTML 净化、四级 SHA-256 指纹计算以及路由过滤匹配。
- **`Database`（`src/db/`）**：维护基于 SQLite WAL 的串行写池（`write_pool`）与并发读池（`read_pool`），承载 `feeds`、`entries`、`channels`、`channel_destinations`、`routes`、`delivery_tasks` 等持久化表，并在启动时自动执行 v0.2.0 原子迁移钩子（`Database::migrate_channels_to_v2`）。
- **`DeliveryDispatcher`（`src/scheduler/`）**：驱动后台订阅源轮询协程、租约制发件箱投递 Worker（含步进流控、配额窗口与 `checkpoint_json` 断点恢复）以及定期维护协程（`NOT EXISTS` 正文回收与 `PRAGMA optimize`）。
- **Axum HTTP 服务（`src/api/`、`src/mcp/`）**：在同一监听端口上挂载内嵌 React 19 WebUI、REST API（`/api/v1/*`）以及 Streamable HTTP MCP 服务端点（`/mcp`）。

```mermaid
flowchart LR
    subgraph Ingest["抓取与解析 (IngestEngine)"]
        F["RSS / Atom / JSON Feed"] --> HC["ProtectedHttpClient<br>(DNS 防 SSRF / 字节上限)"]
        HC --> R["Readability 全文提取<br>(dom_smoothie 独立信号量)"]
        R --> D["四级 SHA-256 指纹 &<br>ammonia HTML 净化"]
    end

    subgraph Storage["SQLite WAL 存储 (Database)"]
        D --> WPool["write_pool (max_connections = 1)"]
        WPool --> E[("entries<br>(永久指纹 + 临时载荷)")]
        WPool --> T[("delivery_tasks<br>(租约 + checkpoint_json)")]
        GC["后台维护协程<br>(NOT EXISTS 载荷 GC)"] -.-> WPool
        RPool["read_pool (query_only = ON)"] --- E
        RPool --- T
    end

    subgraph Outbox["发件箱调度 (DeliveryDispatcher)"]
        T --> Disp["租约领取 & 流控配额<br>(lease_until / credential_group_key)"]
        Disp --> SMTP["SmtpSender (lettre)"]
        Disp --> TG["TelegramSender (Bot API 10.4)"]
        Disp --> NT["NotionSender (2026-03-11)"]
    end

    UI["Axum REST API (/api/v1/*)<br>& React 19 WebUI"] <--> RPool
    UI --> WPool
    MCP["Streamable HTTP (/mcp)<br>(readonly | admin)"] <--> RPool
    MCP --> WPool
```

---

## 2. 四级 SHA-256 指纹去重算法

实现位于 `src/ingest/fingerprint.rs`（`compute_entry_fingerprint`）。

针对不同订阅源在标识符、链接追踪参数与发布时间字段上的差异，FeedCourier 采用带命名空间前缀的四级降级策略计算定长 64 字符的十六进制 SHA-256 指纹（按 `(feed_id, fingerprint_sha256)` 唯一约束去重）：

```mermaid
flowchart TD
    Entry["解析后的单篇条目 (feed-rs)"] --> T1{"第 1 级: 存在非空 guid / id?"}
    T1 -->|"是"| H1["SHA-256('id:' + trim(guid))"]
    T1 -->|"否"| T2{"第 2 级: 存在有效原文链接?"}
    T2 -->|"是"| Norm["normalize_canonical_url:<br>补全相对路径 · 统一小写 scheme/host<br>剥离默认端口、fragment 与营销追踪参数"]
    Norm --> H2["SHA-256('url:' + canonical_url)"]
    T2 -->|"否"| T3{"第 3 级: 源报文显式包含 published_at?"}
    T3 -->|"是 (不回退注入当前系统时间)"| H3["SHA-256('title_ts:' + title + ':' + published_at_unix)"]
    T3 -->|"否"| H4["第 4 级: SHA-256('title_body:' + title + ':' + summary_prefix[..512 bytes])"]
```

| 优先级 | 降级层级 | 哈希输入组成 | 设计考量 |
| :---: | :--- | :--- | :--- |
| **Tier 1** | `guid`（原生 ID） | `id:<trimmed_guid_or_id>` | 当源站提供稳定的 Atom `<id>`、RSS `<guid>` 或 JSON Feed `id` 时优先采用。 |
| **Tier 2** | `canonical_url` | `url:<normalized_canonical_url>` | 经 `normalize_canonical_url` 规范化后计算，消除动态营销追踪参数导致的链接漂移。 |
| **Tier 3** | `title + published_at` | `title_ts:<normalized_title>:<published_at_unix>` | 仅当源报文显式声明发布时间戳时启用；缺失时间戳时不注入 `Utc::now()`，避免每次轮询生成不同指纹。 |
| **Tier 4** | `title + summary` | `title_body:<normalized_title>:<plain_summary_512b>` | 对缺失 ID、链接与发布时间的简讯源，截取清洗后纯文本摘要前 512 字节与标题组合哈希。 |

### URL 规范化规则（`normalize_canonical_url`）

在计算第 2 级指纹及写入 `entries.canonical_url` 前，链接依次执行以下处理：
1. 按 `canonical_url -> entry xml:base -> feed site_url -> feed_url` 基准链将相对路径解析为绝对 `http(s)` URL；
2. 统一小写化 `scheme` 与 `host`，移除默认端口（`:80`、`:443`）与 URL Fragment（`#...`）；
3. 剔除常见追踪参数：所有 `utm_*` 参数，以及 `fbclid`、`gclid`、`dclid`、`msclkid`、`twclid`、`igshid`、`mc_cid`、`mc_eid`、`spm`、`from`、`_hsenc`、`_hsmi`、`mkt_tok`、`vero_id`、`oly_enc_id`、`oly_anon_id`、`rb_clickid`、`s_kwcid`、`yclid`；
4. 对剩余 Query 参数按字典序排序。

### 首次静默初始化（`silent_init`）
新增订阅源或通过 OPML 批量导入时，`silent_init` 默认设为 `true`：首次拉取将存量条目的 `fingerprint_sha256` 写入 `entries` 表并把 `silent_init` 置为 `0`，不向 `delivery_tasks` 派发历史文章任务（若同时指定 `push_latest_one = true`，则仅将最新 1 篇条目入队以验证通道连通性）。


### 积压按时间顺序入队与清除缓存
当一次拉取发现多篇新文章（首次拉取且 `silent_init = false`，或订阅源一次性发布大量文章）时，系统按 `published_at` 从旧到新依次写入并入队；缺少发布时间时，按订阅源自身顺序的倒序处理。`POST /api/v1/feeds/{id}/clear-cache`（以及 MCP `manage_feed` 的 `clear_cache`）会删除该订阅源的 `entries`（级联删除 `delivery_tasks`）、清除 `etag` / `last_modified` 与失败状态，并将 `silent_init` 置为 `0`，使下一次拉取（默认立即）按上述顺序将全部积压入队。

---

## 3. SQLite WAL 读写双池与 `NOT EXISTS` 载荷回收

### 1. 读写连接池分离（`src/db/mod.rs`）

为避免后台高频写入与前端/MCP 查询竞争 SQLite 文件锁而触发 `SQLITE_BUSY`，`Database::connect` 对同一数据库文件（`<DATA_DIR>/feedcourier.db`）建立两个独立的 `sqlx::SqlitePool`：

| 连接池 | 最大连接数 | 连接级 PRAGMA 参数 | 承载负载 |
| :--- | :--- | :--- | :--- |
| **`write_pool`（写池）** | `max_connections = 1` | `journal_mode = WAL`<br>`synchronous = NORMAL`<br>`busy_timeout = 5000`<br>`foreign_keys = ON` | 串行执行所有写事务：条目入库、任务原子领取、`checkpoint_json` 更新、配置修改及 `VACUUM INTO` 在线热备。 |
| **`read_pool`（读池）** | 默认 `8`<br>（`DB_READ_MAX_CONNECTIONS`） | 同上，并额外启用：<br>`PRAGMA query_only = ON` | 并发处理 WebUI 仪表盘查询、任务列表分页、路由读取以及 MCP 只读诊断工具调用，不阻塞写连接。 |

### 2. `NOT EXISTS` 载荷垃圾回收（`purge_expired_entry_payloads`）

FeedCourier 长期保留 `entries.fingerprint_sha256` 用于去重，而将文章标题、原文链接、作者、HTML 正文与媒体列表作为临时载荷管理。系统不维护易因路由删除或通道禁用而失步的引用计数，而是由后台维护协程每小时（或通过 `POST /api/v1/maintenance/gc`）执行一条 `NOT EXISTS` 更新语句：

```sql
UPDATE entries
SET title = NULL,
    canonical_url = NULL,
    author = NULL,
    content_html = NULL,
    first_sentence = NULL,
    summary_text = NULL,
    media_json = NULL,
    payload_purged_at = ?1
WHERE payload_purged_at IS NULL
  AND discovered_at <= ?2
  AND NOT EXISTS (
      SELECT 1
      FROM delivery_tasks dt
      WHERE dt.entry_id = entries.id
        AND dt.status IN ('queued', 'delivering', 'retrying', 'deferred', 'dead_letter')
  );
```

- **死信任务载荷保护**：自 `v0.3.3` 起，尚未处理的 **`dead_letter`** 任务与活跃状态（`queued`、`delivering`、`retrying`、`deferred`）同样会**阻止条目正文载荷被 GC 回收**。因此即使停留时间超过 `RETENTION_HOURS`，完整的 RSS 元数据（`title`、`canonical_url`、`author`、`summary_text`、`content_html`、`media_json`）与重投能力依然完好无损，直至运维人员显式执行**重试**、**忽略（`ignored`）**或**删除**操作；
- **保留窗口与条件回收（`RETENTION_HOURS`）**：参数 `?2` 对应 `now - RETENTION_HOURS * 3600`（默认 `24` 小时）。当条目超过 `RETENTION_HOURS` 且所有关联任务均已结束或解决（`delivered`、`ignored` 或已删除，或未命中任何路由）时，临时载荷列被置为 `NULL` 并记录 `payload_purged_at`，同时永久保留 `entries.fingerprint_sha256` 防止重复投递；
- **部分索引加速**：`idx_entries_gc_candidates ON entries (discovered_at) WHERE payload_purged_at IS NULL` 确保 GC 仅扫描尚未回收载荷的行。

---

## 4. 发件箱状态机、租约恢复与共享凭据流控

实现位于 `src/scheduler/mod.rs`（`DeliveryDispatcher`）与 `src/db/mod.rs`（`claim_next_delivery_task`）。

### 1. 任务状态机

在 `delivery_tasks` 表中，每个投递任务（`1 Task = 1 Entry × 1 Route`）经历以下生命周期状态（括号内为对应的数据库 `status` 枚举值）：

- **待处理（`pending` / SQL `'queued'`）**：路由匹配通过后入队，等待 Worker 领取。
- **租约投递中（`leased` / SQL `'delivering'`）**：Worker 原子领取任务并写入租约截止时间 `lease_until = now + 120s`（`DEFAULT_TASK_LEASE_SECS`）。
- **流控/配额延后（`deferred`）**：通道处于共享凭据步进间隔、触发小时/每日配额上限，或等待 Notion 异步任务（`202 Accepted`）完成时，推迟 `next_attempt_at` 且**不扣减**失败重试次数。
- **退避重试（`failed` / SQL `'retrying'`）**：遇到临时网络错误、上游 `5xx` 或 `429 Too Many Requests` 时，按指数退避（或 `Retry-After`）计算 `next_attempt_at`，在未达最大尝试次数（`DEFAULT_MAX_DELIVERY_ATTEMPTS = 6`）前等待重试。
- **投递成功（`delivered`）**：下游通道确认接收，记录 `completed_at`。
- **死信队列（`dead_letter`）**：连续尝试满 `6` 次仍失败，或遇到不可恢复的 `4xx` 配置/鉴权错误时转入死信。未处理的 `dead_letter` 任务会阻止正文载荷被 GC 清理，便于运维人员在 WebUI 任务检查器（`GET /api/v1/tasks/{id}/entry`）或通过 MCP `get_task_entry` 查看完整 RSS 条目元数据，再按需执行**重投**（`POST /api/v1/tasks/retry` / MCP `resolve_failed_deliveries`）、**忽略**（`POST /api/v1/tasks/ignore`）或**删除**（`POST /api/v1/tasks/delete`，仅删除任务行而保留 `entries.fingerprint_sha256` 永久去重记录，后续轮询绝不会重新入队）。
- **已忽略（`ignored`）**：于 `0005_dead_letter_management.sql` 引入的运维归档终态。用于确认并归档不再需要投递的失败任务、消除红色死信告警，并释放对应条目的正文载荷 GC（在载荷尚未被回收前仍支持按 ID 手动重投）。

```mermaid
stateDiagram-v2
    [*] --> queued: "路由匹配入队 (pending)"
    queued --> delivering: "原子领取 (leased, lease_until = now + 120s)"
    deferred --> delivering: "配额窗口打开或步进到期 (next_attempt_at <= now)"
    retrying --> delivering: "退避时间到达 (next_attempt_at <= now)"
    delivering --> delivering: "进程崩溃 / 租约过期自动接管 (lease_until <= now, 先读 checkpoint_json)"
    delivering --> delivered: "下游确认成功"
    delivering --> retrying: "临时故障 / 429 (attempt_count < 6)"
    delivering --> deferred: "触达配额 / 步进冷却 / Notion 异步轮询 (回退 attempt_count)"
    delivering --> dead_letter: "达到最大尝试次数 (6 次) 或永久 4xx 错误 (阻止载荷 GC)"
    dead_letter --> queued: "重试 (WebUI / REST / MCP resolve_failed_deliveries)"
    dead_letter --> ignored: "忽略 (归档历史并释放载荷 GC)"
    ignored --> queued: "按 ID 手动重投 (载荷尚未回收时)"
    delivered --> [*]
    ignored --> [*]
```

### 2. `lease_until` 过期租约自动接管

`claim_next_delivery_task` 在每次调度周期中通过单条 `UPDATE ... RETURNING *`（同时要求 `routes.enabled = 1`、`channels.enabled = 1` 与 `channel_destinations.enabled = 1`）匹配两类候选行：
1. `status IN ('queued', 'retrying', 'deferred') AND next_attempt_at <= now`
2. `status = 'delivering' AND lease_until <= now`

候选任务的排序为：先处理已过期租约（`delivering`，按 `lease_until`），其余按 `COALESCE(entries.published_at, entries.discovered_at) ASC`、`entries.id ASC`、`delivery_tasks.id ASC`。由于发件箱是全局的，多个订阅源的任务会合并成**一条按时间排列的投递流**，而不是按订阅源分批。

若进程在投递中途因容器重启或断电退出，正在执行的任务在 `120` 秒租约到期后会被后续调度周期自动重新领取。Worker 在发起网络请求前会先读取任务上的 `checkpoint_json`（`DeliveryCheckpoint`），按通道协议执行幂等对账或断点续传（详见[通道协议与投递实现](/zh/reference/channel-protocols)）。

### 3. 共享凭据组流控（`credential_group_key`）与持久化配额账本（`delivery_quota_ledger`）

在双层通道模型（`channels` 账号 + 多个 `channel_destinations` 目的地）下，同一账号下的所有目的地天然共享该账号的凭据、代理、步进间隔、配额与冷却时间。此外，即使存在多个独立账号，只要其底层发信身份一致（同一 SMTP 主机/端口/登录账号与密码 SHA-256 摘要、同一 `api_base_url` 下的同一 Telegram `bot_token`，或同一 Notion `integration_secret`），FeedCourier 会计算出相同的 SHA-256 `credential_group_key` 进行跨账号联动限流（同时确保共用通用用户名但 API Key 不同的 SMTP 账号如 SendGrid `apikey` 彼此隔离）：

- **逐条独立抖动与内存态存储（Pacing & Jitter）**：`DeliveryDispatcher` 在内存中按 `credential_group_key` 维护下一次允许发送时间戳（`pacing_next_allowed_at`）。每次投递**完成后**独立抽取一次 `uniform_random(0..=jitter_max_secs)` 随机秒数，并写入 `next_allowed = completed_at + min_interval_secs + jitter`（同一批任务不共享抖动值）。随机抖动仅驻留内存；进程重启后，首条投递依据 SQLite `delivery_quota_ledger` 中持久化的 `last_completed_at` 满足 `min_interval_secs` 约束（`max(last_completed_at + min_interval_secs, mem_earliest)`），随后恢复完整的带抖动步进；
- **上游 `429` 组级冷却（`cooldown_until`）**：当任一目的地收到下游 `429 Too Many Requests`（含 Telegram `parameters.retry_after` 或 HTTP `Retry-After` 响应头）时，系统按 `credential_group_key` 批量更新所属账号及同凭据组所有账号的 `cooldown_until`；
- **持久化滚动配额账本（`delivery_quota_ledger`）**：每次投递成功时向无业务外键的 `delivery_quota_ledger` 写入 `(credential_group_key, channel_id, completed_at)`（超过 24 小时由维护任务定期清理）。发送前 `get_channel_quota_usage` 改读账本统计过去 `3,600` 秒与 `86,400` 秒内的投递量，并按同 `credential_group_key` 组内最严有效 `hourly_quota` / `daily_quota` 判断，因此删除订阅源、路由、目的地或清除缓存绝不会清零配额或重置步进时间戳；达到上限时任务转入 `deferred` 且不消耗故障重试次数。

### 4. 路由级时区、夏令时安全窗口与全局队列暂停

领取循环之前有两道闸门：

- **路由时区与夏令时（DST）安全时间窗口**：`routes.options_json` 可包含可选的路由级 IANA `timezone`（通过 `resolve_route_timezone` 解析，未设置时继承 `system_settings.timezone`）、`active_windows`（`HH:MM` 区间）与 `active_weekdays`（`1` = 周一 … `7` = 周日）（`src/schedule.rs`）。生效后的路由时区同时用于判定推送时间窗口，以及渲染 SMTP 邮件和 Telegram 富文本 `<footer>` 中的本地文章发布时间（`format_local_timestamp`，格式为 `YYYY-MM-DD HH:MM (UTC±HH:MM)`）。`end` 早于 `start` 的窗口跨午夜；仅 `00:00`–`00:00`（或空列表 `[]`）表示全天，其余非零 `start == end` 窗口会被拒绝并返回 `400 Bad Request`。夏令时切换具备安全边界处理：春季跳变间隙自动向前推进至跳变后首个合法时刻，秋季回拨重叠区间起点取最早时刻、终点取最晚时刻；跨午夜窗口按窗口开始那一天的星期判定。窗口外的任务**不会被丢弃**：保持 `queued` / `deferred` 状态，`next_attempt_at` 被设为下一个窗口开始时间，之后由常规领取查询接管。
- **路由变更时的在途任务同步**：更换路由的 `destination_id` 会在同一事务内重指该路由下 `queued` / `deferred` / `retrying` 任务（清空 `checkpoint_json` 并重置 `attempt_count = 0`，进行中的 `delivering` 任务不受影响）；修改 `active_windows`、`active_weekdays` 或 `timezone` 时会立即将 `queued` / `deferred` 任务的 `next_attempt_at` 重置为当前时间并唤醒发件箱。
- **全局暂停**：`system_settings.outbox_queue` 保存暂停状态与可选的 `resume_at`。暂停期间调度器不领取任何任务，但订阅源轮询与任务入队照常进行。已过期的 `resume_at` 视为已恢复（`GET /api/v1/tasks/queue` 返回 `paused: false`）。恢复后，所有到期任务按上述时间顺序依次发出。

每个任务的投递语言按 `routes.options_json.locale` 解析，缺省时回退到旧版 `system_settings.locale`。WebUI 界面语言只是浏览器本地偏好（`localStorage`），不保存到服务端。

### 5. 调试推送（`POST /api/v1/feeds/preview/push`、MCP `test_push_feed_entry`）

调试推送会实时抓取一条文章，并以内存中的条目直接调用通道发送器发往目标授信 `destination_id`（或兼容单目的地账号的 `channel_id`），支持传入 `options.timezone`。它不写入 `entries` 指纹，也不创建 `delivery_tasks` 行，并绕过路由过滤、时间窗口、全局暂停、步进间隔与配额。Notion 页面的 `FC-ID` 带 `test-` 前缀，下游错误会以 `ok: false` 诊断信息返回给调用方。

---

## 5. 抓取并发隔离与退避熔断

- **轮询与全文提取并发隔离**：订阅源 XML/JSON 轮询受 `DEFAULT_FEED_POLL_CONCURRENCY = 4` 信号量限制（单次响应上限 `DEFAULT_MAX_FEED_BYTES = 10 MiB`）；开启 `fetch_full_content` 的源通过独立的 `DEFAULT_READABILITY_CONCURRENCY = 2` 信号量与 `spawn_blocking` 调用 `dom_smoothie` 提取正文（单页上限 `DEFAULT_MAX_ARTICLE_BYTES = 5 MiB`），避免慢速源站阻塞常规订阅轮询。
- **指数退避与熔断（Circuit Breaker）**：拉取失败时递增 `consecutive_failures` 并进入 `'backoff'` 状态，按 $t_{\text{delay}} = \min(21600,\; t_0 \cdot 2^{\min(n, 8)} + \text{jitter})$ 推迟 `next_poll_at`；当连续失败达到 `DEFAULT_CIRCUIT_BREAKER_THRESHOLD = 15` 次时，`health_status` 转为 `'circuit_open'` 并停止自动轮询，需由管理员在 WebUI 或通过 MCP `reset_and_poll_feed` 复位。
