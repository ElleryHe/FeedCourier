---
description: "CI/CD and release pipeline reference for FeedCourier covering GitHub Actions checks, multi-platform binary builds, Docker Hub multi-arch images, and VitePress deployment."
---

# Release & CI/CD Pipeline

FeedCourier uses six GitHub Actions workflows—**CI** (`.github/workflows/ci.yml`), **Release** (`.github/workflows/release.yml`), **Main PR Guard** (`.github/workflows/main-pr-guard.yml`), **Back-Merge Sync** (`.github/workflows/sync-main-to-develop.yml`), **External PR Review Routing** (`.github/workflows/pr-review-routing.yml`), and **IndexNow** (`.github/workflows/indexnow.yml`)—to run automated checks, enforce `develop → main` release discipline, route external contributor reviews, verify internal documentation links, compile multi-platform binaries, publish multi-architecture Docker Hub images, and notify search engines on docs updates.

---

## Continuous Integration (`.github/workflows/ci.yml`)

Every push to `main` or `develop` and every pull request runs:

1. **Frontend Verification (`web/`)**:
   - `pnpm --dir web install --frozen-lockfile`
   - `pnpm --dir web run typecheck` (`tsc -b --noEmit` TypeScript project-references check)
   - `pnpm --dir web build` (produces `web/dist` for `rust-embed`)
2. **Documentation Build & Link Verification (`docs/`)**:
   - `pnpm --dir docs install --frozen-lockfile`
   - `pnpm --dir docs build` (VitePress static build checking internal links across `/` and `/zh/`)
3. **Rust Formatting, Linting & Test Suite**:
   - `cargo fmt --all -- --check`
   - `cargo clippy --all-targets --locked -- -D warnings`
   - `cargo test --all-targets --locked` (unit and integration tests covering 4-tier deduplication, `NOT EXISTS` GC, SSRF connect-time guards, SMTP `Force-From`, Telegram 10.4 modes, Notion `2026-03-11` Markdown v2, REST API, and MCP tools)
4. **License & Dependency Supply-Chain Audit**:
   - `cargo deny check advisories licenses bans sources` (`deny.toml` verifying RustSec advisories, yanked crates, `AGPL-3.0` compatibility, bans, and sources)
5. **Dockerfile & Entrypoint Check (`docker-web-stage`)** and **Merge Gate (`CI Gate`)**:
   - Verifies `docker-entrypoint.sh` privilege drop and Docker build stages, then aggregates all five jobs into the single **`CI Gate`** check (`if: always()`).
   - Both **`develop`** and **`main`** enforce **`CI Gate`** via GitHub Rulesets; **`main`** additionally enforces **`Allow only develop -> main PRs`** (`.github/workflows/main-pr-guard.yml`) so only curated release PRs from `develop` can merge and trigger automated releases.

---

## Branching & Back-Merge Workflow (`develop` + `main`)

- **`develop`** carries full day-to-day commit history, contributor PRs, and automated bot PRs (Dependabot & Stitch Loop). Repository admins hold direct-push bypass on `develop`, while all bots and contributors must pass **`CI Gate`** via PR.
- **`main`** stays the default branch and keeps a clean one-commit-per-release history via **Squash and merge** from `develop → main`.
- After every push to `main`, **`.github/workflows/sync-main-to-develop.yml`** uses a scoped GitHub App token (`contents: write`, granted bypass on `develop` only—never `main`) to back-merge `origin/main` into `develop` with `git merge --no-ff`. Routine zero-diff release alignments append `[skip ci]`, while real hotfix diffs automatically trigger CI on `develop`.

---

## Automated Release Workflow (`.github/workflows/release.yml`)

Merging a release PR into `main` with an bumped `version` in `Cargo.toml` (where tag `v<version>` does not yet exist on `origin`) automatically triggers the release pipeline—no manual Git tag push is required. Manual `v*.*.*` tag pushes and `workflow_dispatch` dry-runs remain supported as fallbacks, while non-version-bump commits on `main` are automatically detected and skipped in `prepare`:

```mermaid
flowchart LR
    Merge["Merge to main\n(new Cargo.toml version)"] --> Prep["Job 0: prepare\n(Check v<version> tag)"]
    Prep --> Web["Job 1: Build web/dist\n(Node 24 + pnpm 10)"]
    Web --> Linux["Job 2: Linux Binaries\n(x86_64 & aarch64)"]
    Web --> Mac["Job 3: macOS Binaries\n(arm64 & x86_64)"]
    Web --> DockerBuild["Job 4a: Native Docker Builds\n(ubuntu-24.04 & ubuntu-24.04-arm)"]
    DockerBuild --> DockerMerge["Job 4b: Merge Multi-Arch Manifest\n(imagetools create)"]
    Linux --> GH["Job 5: Push Annotated Tag v<version>\n+ Publish GitHub Release"]
    Mac --> GH
    DockerMerge --> GH
```

### 1. Planned Version Detection & Multi-Platform Binaries

`prepare` inspects `version` in `Cargo.toml` and checks whether `refs/tags/v<version>` already exists on `origin`. When a new version is detected, downstream jobs build locked, stripped release archives containing `feedcourier`, `LICENSE`, `README.md`, and `README.zh-CN.md` for:

- `x86_64-unknown-linux-gnu` (built on `ubuntu-24.04`)
- `aarch64-unknown-linux-gnu` (built on `ubuntu-24.04-arm`)
- `aarch64-apple-darwin` (built on `macos-15-intel`, `MACOSX_DEPLOYMENT_TARGET=11.0`)
- `x86_64-apple-darwin` (built on `macos-15-intel`, `MACOSX_DEPLOYMENT_TARGET=11.0`)

Once all four `.tar.gz` archives and the multi-arch Docker Hub manifest succeed, the `release` job creates and pushes the annotated Git tag `v<version>` onto the `main` commit, generates `SHA256SUMS.txt`, extracts the matching `CHANGELOG.md` section, and publishes the **GitHub Release** (automatically marking `-rc`, `-beta`, or `-alpha` versions as pre-releases).

### 2. Multi-Arch Docker Hub Publishing (`elleryhe/feedcourier`)

In parallel, `docker-build` compiles `linux/amd64` natively on `ubuntu-24.04` and `linux/arm64` natively on `ubuntu-24.04-arm` (without QEMU emulation, caching external Cargo dependencies independently per architecture and pushing by digest), and `docker` combines both digests via `docker buildx imagetools create` to **[Docker Hub (`elleryhe/feedcourier`)](https://hub.docker.com/r/elleryhe/feedcourier)**:

- **Published Image Tags**:
  - `<version>` (e.g., `0.3.0`)
  - `<major>.<minor>` (e.g., `0.3`)
  - `<major>` (enabled from `1.0.0`+)
  - `latest` (for stable non-prerelease tags)
- **Required GitHub Actions Secrets / Variables**:
  - `DOCKERHUB_USERNAME` *(Secret)* — Docker Hub account username.
  - `DOCKERHUB_TOKEN` *(Secret)* — Docker Hub Personal Access Token (`Read & Write` scope).
  - `DOCKERHUB_REPO` *(Optional Variable)* — Overrides the target repository name (defaults to `<DOCKERHUB_USERNAME>/feedcourier`).
  - `SITE_DISPATCH_TOKEN` *(Optional Secret in `release` Environment)* — Fine-grained PAT scoped to `ElleryHe/feedcourier-site` (`Contents: Read & Write`) that sends an instant `repository_dispatch` (`feedcourier-release`) to refresh the `feedcourier.com` portal version badge right after release (skipped non-blockingly when unset; the portal's scheduled check still syncs automatically).
- **Publishing Environment & Tag Protection**:
  - `docker-build`, `docker`, and `release` target the **`release`** GitHub Environment so Docker Hub credentials and release publishing can be scoped strictly to `main` and `v*.*.*` tags via Environment deployment rules.
  - Protect `v*.*.*` tags with a GitHub Tag Ruleset blocking tag deletions and updates (while allowing `github-actions[bot]` to create new release tags on `main`).

---

## Release Checklist

When preparing a new release (e.g., merging `develop` into `main`), keep all version references synchronized before opening the release PR:

1. **Synchronize the release version across all files**:
   - `Cargo.toml` (`[package].version`)
   - `Cargo.lock` (`feedcourier` package entry)
   - `web/package.json` (`version`)
   - `docs/package.json` (`version`)
   - `web/src/api/types.ts` (`DEFAULT_VERSION`)
   - `src/plugins/market_snapshot.json` (sync built-in marketplace snapshot with `ElleryHe/FeedCourier-Plugins`)
   - `CHANGELOG.md` (add the matching `## [<version>] - YYYY-MM-DD` section and comparison links)
2. **Run local verification checks on `develop`**:
   ```bash
   pnpm --dir web run typecheck && pnpm --dir web build
   pnpm --dir docs build
   cargo fmt --all -- --check
   cargo clippy --all-targets --locked -- -D warnings
   cargo test --all-targets --locked
   ```
3. **Open and Squash-merge the `develop → main` PR**: Once merged, GitHub Actions automatically tags `v<version>`, builds all four platform archives, publishes the multi-arch Docker Hub manifest, creates the GitHub Release, and back-merges `main` into `develop` (`[skip ci]`) via `sync-main-to-develop.yml`.

---

## Documentation Site Deployment (`feedcourier.ellery.me`)

The bilingual VitePress documentation site in `docs/` deploys to **Cloudflare Workers Static Assets** via `docs/wrangler.jsonc`, and `.github/workflows/indexnow.yml` submits changed documentation URLs to IndexNow on pushes to `main`:

| Setting | Value |
| :--- | :--- |
| **Worker Name** | `feedcourier` |
| **Root Directory** | `docs` (plain directory path, without wildcards) |
| **Build Watch Paths** | `docs/**` (only triggers builds when files under `docs/` change) |
| **Build Command** | `pnpm run build` |
| **Deploy Command** | `npx wrangler deploy` (Non-production / PR preview: `npx wrangler preview` via `"previews": {}`) |
| **Output Directory** | `./.vitepress/dist` |
| **Custom Domain** | `https://feedcourier.ellery.me` (`Production branch: main`, preview URLs generated automatically on `develop` via `"previews": {}`) |
