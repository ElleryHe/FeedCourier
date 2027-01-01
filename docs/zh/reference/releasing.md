---
description: "FeedCourier 持续集成、自动化发版与文档站部署说明：GitHub Actions 检查、四平台二进制构建、Docker Hub 多架构镜像与 Cloudflare 静态部署。"
---

# 持续集成、自动化发版与文档部署

FeedCourier 使用六条 GitHub Actions 流水线——**CI**（`.github/workflows/ci.yml`）、**自动化发版**（`.github/workflows/release.yml`）、**主分支 PR 守卫**（`.github/workflows/main-pr-guard.yml`）、**回合并同步**（`.github/workflows/sync-main-to-develop.yml`）、**外部 PR 评审路由**（`.github/workflows/pr-review-routing.yml`）与 **IndexNow 推送**（`.github/workflows/indexnow.yml`）——共同负责代码检查、分支纪律守卫、外部贡献者评审通知、许可证合规校验、四平台二进制编译、Docker Hub 多架构镜像构建，并通过 Cloudflare Workers Static Assets 部署中英双语文档站（`feedcourier.ellery.me`）。

---

## 1. 持续集成流水线（`.github/workflows/ci.yml`）

每次向 `main` 或 `develop` 分支推送代码或发起 Pull Request 时，CI 并行执行以下检查任务：

1. **WebUI 构建与类型检查（`web`）**：
   - 环境：Node.js 24 + `pnpm` 10（启用 `--frozen-lockfile`）；
   - 执行 `pnpm --dir web run typecheck`（`tsc -b --noEmit`）TypeScript 类型检查与 `pnpm --dir web build` 生产构建，并将生成的 `web/dist` 作为构件上传供 Rust 编译内嵌。
2. **Rust 后端检查与测试（`rust`）**：
   - 下载 `web/dist` 前端静态产物（由 `rust-embed` 内嵌进二进制）；
   - 执行 `cargo fmt --all --check` 格式检查；
   - 执行 `cargo clippy --all-targets -- -D warnings` 静态分析；
   - 执行 `cargo test --all-targets` 单元与集成测试（覆盖四级去重、SSRF 拦截、DNS Rebinding、租约恢复、三大通道协议与 MCP 提示词注入防护）；
   - 执行 `cargo build --release --locked` 验证 Release 构建。
3. **开源许可证与供应链审计（`license-audit`）**：
   - 运行 `cargo deny check advisories licenses bans sources`，校验 RustSec 安全公告、yanked crate 以及所有第三方 Crate 依赖与主程序 `AGPL-3.0` 和子库 `telegram-rich`（`MIT OR Apache-2.0`）的许可证兼容性。
4. **VitePress 双语文档站构建与死链检测（`docs`）**：
   - 运行 `pnpm --dir docs build`，通过 VitePress 构建期死链检测排查中英文内部断链或语法错误。
5. **容器入口校验与合入总门禁（`docker-web-stage` & `CI Gate`）**：
   - 验证 `docker-entrypoint.sh` 降权逻辑与 Dockerfile 构建阶段，最终通过 **`CI Gate`** 汇总任务（`if: always()`）要求上述全部 5 个任务均为 `success` 才放行；**`develop`** 与 **`main`** 分支的规则集均要求通过 **`CI Gate`**，且 **`main`** 额外强制要求 **`Allow only develop -> main PRs`**（`.github/workflows/main-pr-guard.yml`），防止非发版 PR 直接合入并触发自动发版。

---

## 分支模型与自动回合并闭环（`develop` + `main`）

- **`develop`（持久集成开发分支）**：承载全部日常细粒度提交历史、外部贡献者 PR 与自动化 Bot PR（Dependabot / Stitch Loop）。仓库管理员保留直推豁免，所有 Bot 与外部 PR 均须通过 **`CI Gate`** 后合入。
- **`main`（默认展示与唯一发版分支）**：仅接受来自本仓 `develop` 的发版 PR，通过 **Squash and merge** 保持「每版本 1 条提交」的极简历史。
- **自动单向回合并（`.github/workflows/sync-main-to-develop.yml`）**：每次 `main` 更新后，使用最小权限 GitHub App 令牌（仅限 `contents: write`，仅在 `develop` 规则集放行、绝不放行 `main`）对 `develop` 自动执行 `git merge --no-ff origin/main`。常规 Squash 发版零文件差异时自动附加 `[skip ci]` 零冗余开销对齐 `merge-base`，真实 Hotfix 改动则自动在 `develop` 触发全套 CI 校验。

---

## 2. 自动化版本发布流水线（`.github/workflows/release.yml`）

当包含新计划版本号（`Cargo.toml` 中的 `version`）的 PR 合入 `main` 分支，且远端尚不存在对应 `v<version>` 标签时，将**自动触发**完整构建、打标与发版流水线（若 `main` 上的普通提交未升级版本号且对应标签已存在，`prepare` 任务会自动跳过后续构建；同时也兼容手动推送 `v*.*.*` 标签或 `workflow_dispatch` 演练构建）：

```mermaid
flowchart LR
    Merge["合入 main 分支\n(Cargo.toml 含新版本号)"] --> Prep["Job 0: prepare\n(检测 v<version> 标签)"]
    Prep --> Web["Job 1: 构建 web/dist\n(Node 24 + pnpm 10)"]
    Web --> Linux["Job 2: Linux 二进制\n(x86_64 & aarch64)"]
    Web --> Mac["Job 3: macOS 二进制\n(arm64 & x86_64)"]
    Web --> DockerBuild["Job 4a: 原生双架构镜像\n(ubuntu-24.04 & ubuntu-24.04-arm)"]
    DockerBuild --> DockerMerge["Job 4b: 合并多架构 Manifest\n(imagetools create)"]
    Linux --> GH["Job 5: 推送 v<version> 附注标签\n+ 发布 GitHub Release"]
    Mac --> GH
    DockerMerge --> GH
```

### 第一步：计划版本检测与四平台二进制打包
- `prepare` 任务读取 `Cargo.toml` 中的 `version` 并检查远端是否存在 `refs/tags/v<version>`；确认需要发版后启动后续编译；
- 分别在对应运行器上编译并 `strip` 符号表，打包包含 `feedcourier` 单文件二进制、`LICENSE`、`README.md` 与 `README.zh-CN.md` 的四个 `.tar.gz` 归档包：
  - `feedcourier-<version>-x86_64-unknown-linux-gnu.tar.gz`（`ubuntu-24.04`）
  - `feedcourier-<version>-aarch64-unknown-linux-gnu.tar.gz`（`ubuntu-24.04-arm`）
  - `feedcourier-<version>-aarch64-apple-darwin.tar.gz`（`macos-15-intel`，`MACOSX_DEPLOYMENT_TARGET=11.0`）
  - `feedcourier-<version>-x86_64-apple-darwin.tar.gz`（`macos-15-intel`，`MACOSX_DEPLOYMENT_TARGET=11.0`）

### 第二步：Docker Hub 原生双架构镜像并行构建与合并推送
- `docker-build` 矩阵任务分别在原生 `ubuntu-24.04`（`linux/amd64`）与 `ubuntu-24.04-arm`（`linux/arm64`）运行器上并行编译镜像（无需 QEMU 指令模拟，按架构独立缓存 Cargo 外部依赖层），并按不可变摘要（`push-by-digest`）推送分片；随后由 `docker` 任务调用 `docker buildx imagetools create` 合并生成统一的多架构 Manifest 并发布至 [`elleryhe/feedcourier`](https://hub.docker.com/r/elleryhe/feedcourier)；
- **镜像标签规则**：
  - `<version>`（如 `0.3.0`）
  - `<major>.<minor>`（如 `0.3`）
  - `<major>`（自 `1.0.0` 正式版起启用）
  - `latest`（仅对不带 `-rc` / `-beta` / `-alpha` 后缀的正式版标签更新）
- **发布环境隔离与标签保护**：
  - `docker-build`、`docker` 与 `release` 任务绑定至 **`release`** GitHub Environment，可在仓库设置中限制仅 `main` 分支与 `v*.*.*` 标签可部署并将 Docker Hub 凭据收口到该环境；
  - 可在 `release` 环境额外配置可选 Secret `SITE_DISPATCH_TOKEN`（仅授权 `ElleryHe/feedcourier-site` 的 `Contents: Read & Write` 细粒度 PAT），发版完成后即刻发送 `repository_dispatch` 自动刷新 `feedcourier.com` 版本标签（未配置时自动跳过，由官网 6 小时定时任务兜底同步）；
  - 建议配置 `v*.*.*` Tag Ruleset 禁止删除与覆盖既有版本标签（保持 `github-actions[bot]` 创建新标签的权限）。

### 第三步：自动打标、`CHANGELOG.md` 提取与 `SHA256SUMS.txt` 发布
- 当四平台二进制包与多架构容器镜像**全部构建成功**后，`release` 任务才会在当前 `main` 提交上自动创建并推送附注标签 `v<version>`（避免中途构建失败留下残缺标签，且使用内置 `GITHUB_TOKEN` 推送不会重复触发二次流水线）；
- 通过 `awk` 从根目录 `CHANGELOG.md` 中截取对应 `## [<version>]` 章节的更新说明，对 4 个平台的 `.tar.gz` 压缩包生成 `SHA256SUMS.txt` 校验文件，并调用 `softprops/action-gh-release` 创建 GitHub Release。

---

## 3. 标准发版操作清单（Release Checklist）

发布新版本（例如从 `develop` 合入 `main`）时，在 `develop` 同步全部版本号文件并通过检查后合并 PR，即可自动完成打标与发版：

1. **同步以下所有文件中的计划版本号**：
   - `Cargo.toml`（`[package].version`）
   - `Cargo.lock`（`feedcourier` 包版本号）
   - `web/package.json`（`version`）
   - `docs/package.json`（`version`）
   - `web/src/api/types.ts`（`DEFAULT_VERSION`）
   - `src/plugins/market_snapshot.json`（与 `ElleryHe/FeedCourier-Plugins` 保持内置市场快照同步）
   - `CHANGELOG.md`（新增对应 `## [<version>] - YYYY-MM-DD` 章节与对比链接）
2. **在 `develop` 分支执行并确保本地检查全部通过**：

```bash
pnpm --dir web run typecheck && pnpm --dir web build
pnpm --dir docs build
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --all-targets --locked
```

3. **发起 `develop → main` 发版 PR 并执行 Squash and merge**：合并后 GitHub Actions 将自动创建 `v<version>` 附注标签、构建四平台归档与双架构 Docker 镜像、发布 GitHub Release，并由 `sync-main-to-develop.yml` 自动零差异（`[skip ci]`）回合并至 `develop`。

---

## 4. 文档站（`feedcourier.ellery.me`）部署说明

中英双语文档站基于 **VitePress** + **`vitepress-plugin-mermaid`** 构建，托管于 **Cloudflare Workers Static Assets**，并在文档变更合入 `main` 时通过 `.github/workflows/indexnow.yml` 向 IndexNow 推送更新 URL。

配置文件位于 `docs/wrangler.jsonc`：

- **Worker 名称（Worker name）**：`feedcourier`
- **构建根目录（Root directory）**：`docs`（注意填写目录名 `docs`，不要带通配符）
- **构建监控路径（Build watch paths）**：`docs/**`（仅当 `docs/` 目录下文件变更时触发构建）
- **构建命令（Build command）**：`pnpm run build`
- **静态产物目录（Assets directory）**：`./.vitepress/dist`
- **部署命令（Deploy command）**：`npx wrangler deploy`（非生产分支 / PR 预览命令为 `npx wrangler preview`，配置 `"previews": {}`）
- **自定义域名路由**：`https://feedcourier.ellery.me`（推送至 `develop` 分支且涉及 `docs/**` 变更时自动生成 Cloudflare Preview URL，合入 `main` 分支后发布至生产域名）。
