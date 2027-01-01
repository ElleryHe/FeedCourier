> [!IMPORTANT]
> **Target the `develop` branch (not `main`)** — `main` is reserved exclusively for release merges from `develop`. All feature, bugfix, documentation, and dependency PRs must target `develop`.
> **请将目标分支设为 `develop`（而非 `main`）** — `main` 仅用于从 `develop` 合并发布正式版本。

## Summary

<!-- Briefly describe what this PR changes and why. -->

## Linked Issue

<!-- e.g. Fixes #123, or "N/A" for small fixes. -->

## Verification Checklist

- [ ] Target branch is set to `develop` (not `main`)
- [ ] `cargo fmt --all --check` passes
- [ ] `cargo clippy --all-targets -- -D warnings` passes
- [ ] `cargo test --all-targets` passes (with regression tests added/updated where applicable)
- [ ] `pnpm --dir web run typecheck && pnpm --dir web test && pnpm --dir web build && pnpm --dir web run verify:bundle` passes (if `web/` changed)
- [ ] `pnpm --dir docs build` passes (if `docs/` changed)
- [ ] `cargo deny check advisories licenses bans sources` passes (if dependencies changed)
- [ ] Outbound HTTP SSRF guardrails (`src/net/ssrf.rs`) and `/mcp` credential/recipient trust boundaries are preserved
