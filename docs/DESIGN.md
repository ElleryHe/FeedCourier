# Design System: FeedCourier Brand Portal & Documentation

> **Scope**: This specification governs FeedCourier's public-facing **Brand Portal** (`ElleryHe/feedcourier-site` at `https://feedcourier.com`) and **Bilingual VitePress Documentation** (`ElleryHe/FeedCourier` under `docs/` at `https://feedcourier.ellery.me`). It is intentionally separate from the operational React WebUI Console specification in the main repository root (`DESIGN.md` for `web/`).

## 1. Visual Theme & Atmosphere

FeedCourier's public brand surface pairs crisp monochrome engineering restraint with an approachable, luminous **Signal Emerald** identity—communicating single-binary Rust speed, self-hosted trustworthiness, and zero-bloat clarity across both English (`en-US`) and Simplified Chinese (`zh-CN`).

- **Aesthetic & Materiality**: Clean editorial developer portal on neutral Zinc paper surfaces with subtle `1px` borders, soft ambient radial emerald glow behind the hero (`680px × 320px`), dark-chrome terminal code snippets, and subtle hover elevation (`-1px` / `-2px` translateY with Emerald border accent).
- **How It Differs from the WebUI Console**: While the operational console (`web/`) keeps primary buttons Ink Charcoal and uses compact `12px`–`14px` telemetry density, the public Brand & Docs surface elevates **Signal Emerald (`#10b981`)** into the hero display gradient, primary CTA fill, and interactive link accents, paired with spacious editorial typography (`16px`–`17px` lead copy, `1.6`–`1.7` line height).
- **Dual-Theme Parity (Light + Dark)**:
  - **Light Theme (Canonical Baseline)**: Paper Zinc canvas (`#fafafa`) with Pure White elevated cards (`#ffffff`), Muted Zinc secondary wells (`#f4f4f5`), and `#e4e4e7` dividers.
  - **Dark Theme**: Portal responds to `prefers-color-scheme: dark` (`#09090b` canvas, `#121215` elevated card surface, `#27272a` border, `#34d399` luminous emerald); VitePress docs toggle via `.dark` class (`#09090b` bg, `#121215` alt, `#18181b` elevated/soft).

## 2. Color Palette & Roles

Consolidated directly from `feedcourier-site/public/styles.css` and `docs/.vitepress/theme/custom.css`.

### Primary Foundation (Light / Dark)
- **Paper Canvas (`#fafafa` · `--bg` / `--vp-c-bg`)** · Dark: **Obsidian Zinc (`#09090b`)** — Page root canvas and backdrop under sticky headers.
- **Pure White (`#ffffff` · `--bg-elevated` / `--vp-c-bg-elv`)** · Dark: **Deep Slate Surface (`#121215` portal / `#18181b` docs)** — Capability cards, secondary buttons, language switcher pill, and VitePress elevated panels.
- **Soft Zinc (`#f4f4f5` · `--bg-muted` / `--vp-c-bg-soft`)** · Dark: **Carbon Surface (`#18181b`)** — Docs sidebar/alt canvas, plugin marketplace cards, and subtle surface recesses.
- **Hairline Border (`#e4e4e7` · `--border`)** · Dark: **Carbon Hairline (`#27272a`)** — `1px` borders on headers, cards, secondary buttons, code containers, and footers.
- **Terminal Chrome (`#18181b` · `--code-bg`)** · Dark: **Deep Terminal (`#121215`)** — Always-dark Quick Start Docker snippet card with `#f4f4f5` / `#e4e4e7` monospaced command text.

### Brand & Interactive (WCAG 2.1 AA ≥ 4.5:1)
- **Emerald Primary CTA & Text (`#047857` · `--brand-cta` / `--brand-strong` / `--vp-c-brand-1`)** · Dark: **Luminous Emerald (`#34d399` with `#09090b` button ink)** — Light primary CTA fill (`5.48:1` white text), hover `#065f46` (`7.68:1`), eyebrow/card tags, hero gradient, and VitePress active documentation links (`5.25:1` on `#fafafa`).
- **Signal Emerald Accent (`#10b981` · `--brand`)** · Dark: **Luminous Emerald (`#34d399`)** — Decorative brand mark pulse, hover border accents, release status dot, and dark-mode primary button hover (`#10b981` with `#09090b` text, `7.84:1`).
- **Emerald Deep (`#064e3b` · `--vp-c-brand-3`)** — Pressed/deep documentation accent.
- **Emerald Glow (`rgba(16, 185, 129, 0.12)` · `--brand-soft` / `rgba(4, 120, 87, 0.12)` `--vp-c-brand-soft`)** · Dark: `rgba(52, 211, 153, 0.14–0.16)` — Top hero ambient radial backdrop and eyebrow pill fill.

### Typography & Text Hierarchy
- **Ink Charcoal (`#18181b` · `--text`)** · Dark: **Chalk White (`#fafafa`)** — Hero headlines, section headers, brand wordmark, and primary card titles.
- **Slate Body (`#52525b` · `--text-secondary`, `--text-muted` light)** · Dark: **Mist Gray (`#a1a1aa` · `--text-secondary`, `--text-muted` dark)** — Hero lead copy, capability card descriptions, top navigation links, and WCAG AA footer metadata (`7.76:1` on `#09090b`).

### Functional / Marketplace Badge Accents (Docs · WCAG AA Light / Dark)
- **Built-in Plugin**: `#047857` on `#ecfdf5` (light) / `#34d399` on `rgba(2, 44, 34, 0.7)` (dark) — Core bundled plugins (`Link Rewrite`).
- **External / JS Plugin**: `#0369a1` on `#f0f9ff` (light) / `#38bdf8` on `rgba(8, 47, 73, 0.7)` (dark) — Marketplace JS plugins (`ntfy`, `Bark`).
- **Roadmap / Permission Cue**: `#92400e` on `#fffbeb` (light) / `#fcd34d` on `rgba(69, 26, 3, 0.7)` (dark) — Coming-soon badges and network-permission tags (`.fc-tag-perm`).

## 3. Typography Rules

Designed for crisp bilingual Latin + Simplified Chinese legibility without heavy external web-font blocking (zero-build static performance on `feedcourier.com`).

### Typeface Families
- **Editorial Sans**: `-apple-system, BlinkMacSystemFont, "Segoe UI", "Inter", "PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", sans-serif` — High-legibility system grotesk with native macOS/Windows CJK balance (`text-rendering: optimizeLegibility`, `-webkit-font-smoothing: antialiased`).
- **Command & Tag Monospace**: `ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace` (`--vp-font-family-mono` in VitePress) — Used for Docker commands, inline paths (`/data`, `/mcp`), plugin IDs, and hook/permission chips.

### Type Scale & Hierarchy
| Role | Specification | Tracking / Line Height | Usage |
| :--- | :--- | :--- | :--- |
| **Hero Display (`h1`)** | `clamp(2.1rem, 4.6vw, 3.25rem)` (`34px`–`52px`), `800` | `-0.03em` / `1.14` | Portal landing headline with `#10b981 → #34d399` brand wordmark gradient |
| **Hero Lead** | `1.08rem` (`17.3px`), `400`, `max-width: 680px` | Normal / `1.7` | Concise value proposition under hero display |
| **Section Heading (`h2`)** | `1.25rem` (`20px`), `700` | `-0.02em` / `1.3` | Capability band headings and docs section titles |
| **Brand Wordmark & Card Title (`h3`)** | `1.02rem`–`1.05rem` (`16.3px`–`16.8px`), `700` | `-0.01em`–`-0.02em` / `1.35` | Header logo label, portal capability cards, plugin marketplace titles |
| **Navigation & CTA** | `0.9rem`–`0.95rem` (`14.4px`–`15.2px`), `500–600` | Normal | Sticky header links, primary/secondary CTA buttons |
| **Body & Card Copy** | `0.9rem` (`14.4px`) portal / `16px` docs prose, `400` | Normal / `1.6` | Card descriptions, documentation paragraphs, footer links |
| **Code Snippets** | `0.85rem` (`13.6px`), `400`, monospace | Normal / `1.65` | Quick Start Docker card and VitePress fenced code blocks |
| **Eyebrow & Card Tag** | `0.74rem`–`0.82rem` (`11.8px`–`13.1px`), `600` | `+0.06em` uppercase (tags) / `+0.01em` (eyebrow) | Hero eyebrow pill, uppercase capability category tags, `.fc-badge` pills |

## 4. Component Stylings

### Portal Components (`feedcourier-site/public/styles.css`)
- **Sticky Translucent Header (`.site-header`)**: `64px` height, `backdrop-filter: blur(12px)` over `82%` tinted `--bg`, `1px` bottom hairline. Left brand mark (`28×28px` light/dark SVG swap) + right horizontal nav (`gap: 20px`) ending with a pill `.lang-switch` (`border-radius: 999px`, `4px 10px`, Emerald hover border).
- **Primary & Secondary CTAs (`.btn`)**: `10px` radius, `11px 22px` padding, `600` weight, `-1px` vertical lift on hover. `.btn-primary` uses solid `#10b981` with white text (hover `#059669`); `.btn-secondary` uses `--bg-elevated` with `1px` `--border` (hover `--brand`).
- **Dark-Chrome Snippet Card (`.snippet-card`)**: Centered `max-width: 720px`, `14px` radius (`--radius`), `#18181b` body, subtle top bar (`10px 16px`, `rgba(255,255,255,0.08)` divider) with right-aligned `.copy-btn` (`6px` radius, Emerald tint on hover), and soft ambient drop shadow.
- **Capability Cards (`.card`)**: `14px` radius, `22px` padding, `1px` `--border`, `--bg-elevated` fill. Stacked layout (`gap: 10px`): uppercase Emerald `.card-tag`, crisp `h3`, secondary description, and anchored bottom `.card-link` (`→`) shifting to Emerald on hover alongside a `-2px` lift.
- **Minimal Footer (`.site-footer`)**: `1px` top border, `28px` vertical padding, left copyright + AGPL-3.0 notice and right horizontal links (`Documentation`, `GitHub`, `Plugins Registry`, `Release RSS`).

### Documentation Components (`docs/.vitepress/theme/custom.css`)
- **VitePress Hero & Feature Tiles (`.VPFeature`)**: Brand-gradient hero wordmark (`120deg, #10b981 30%, #34d399`), blurred ambient emerald halo (`blur(56px)` behind the logo), and bordered feature cards highlighting in `--vp-c-brand-1` on hover.
- **Plugin Marketplace Grid (`.fc-plugin-card`)**: Responsive `repeat(auto-fill, minmax(290px, 1fr))` grid (`16px` gap), `12px` radius, `20px` padding, `--vp-c-bg-soft` surface, top title + pill `.fc-badge` (`999px` radius), mono `.fc-tag` chips (`6px` radius, hook & permission border accents), and bottom link bar separated by `1px` divider.

## 5. Layout Principles

- **Canonical Desktop Viewport**: Captured and evaluated at `1280×800`.
- **Portal Grid (`feedcourier.com`)**: Centered `.container` capped at `max-width: 1040px` with `24px` horizontal gutters. Hero uses generous vertical breathing room (`76px` top / `48px` bottom); capability band uses `3` equal columns (`gap: 16px`), collapsing to `2` columns at `<= 860px` and `1` column at `<= 600px` (where header wraps cleanly and hero padding tightens to `48px / 36px`).
- **Docs Reading Grid (`feedcourier.ellery.me`)**: Standard VitePress 3-column desktop reading frame (sticky top navbar + left collapsible section sidebar + comfortable centered markdown prose column + right "On this page" outline) with native Mermaid pipeline flowcharts and tabbed code blocks.
- **Cross-Site Navigation Contract**: `feedcourier.com` serves as the concise brand gateway & quick-start launchpad; every primary CTA and capability card deep-links into the matching bilingual section on `feedcourier.ellery.me` (`/` ↔ `/zh/`), preserving locale continuity between EN and 简体中文.

## 6. Design System Notes for Stitch Generation

- **Atmosphere Keywords**: Crisp Zinc & Signal Emerald developer brand portal, luminous `#10b981 → #34d399` hero accent, ambient top radial glow, Paper White `#fafafa` / Obsidian `#09090b` dual-mode surfaces, dark-chrome Docker command cards, lightweight zero-build static elegance, bilingual EN / 简体中文 typography.
- **Canonical Palette Summary**:
  - Brand: Signal Emerald `#10b981`, Emerald Strong `#059669`, Luminous Dark Emerald `#34d399`, Ambient Glow `rgba(16, 185, 129, 0.12)`
  - Light Surfaces & Ink: Paper `#fafafa`, White `#ffffff`, Soft Zinc `#f4f4f5`, Border `#e4e4e7`, Primary Ink `#18181b`, Slate `#52525b`, Muted `#71717a`
  - Dark Surfaces & Ink: Obsidian `#09090b`, Deep Slate `#121215`, Carbon `#18181b`, Border `#27272a`, Chalk `#fafafa`, Mist `#a1a1aa`
- **Strict Guardrails (Avoid)**:
  - Do NOT introduce heavy SaaS gradients (purple/pink/blue blobs), stock 3D illustrations, cookie popups, pricing tiers, or external JS frameworks on `feedcourier.com` (preserve zero-build lightweight static HTML/CSS ethos).
  - Do NOT conflate this Brand & Docs aesthetic with the operational WebUI Console (`web/`), which intentionally uses compact `12px` Ink Charcoal controls without hero glows.
  - Always maintain EN (`/` ) and 简体中文 (`/zh/`) visual & link parity.
- **Component Prompts for Future Stitch Screens**:
  1. **Portal Release Highlight & Architecture Strip**: *"Design a concise 'What's New & Architecture' section for the FeedCourier `feedcourier.com` static brand portal (`1040px` max-width container on `#fafafa` canvas, `#ffffff` `14px`-rounded cards with `1px` `#e4e4e7` borders, Signal Emerald `#10b981` tags and hover borders). Show a crisp 3-step pipeline strip (`Poll & Extract → Durable SQLite Outbox → Multi-Channel Dispatch`) plus a subtle `v0.3.7` release badge linking to `feedcourier.ellery.me`."*
  2. **Documentation Quick-Start Comparison Callout**: *"Design a VitePress documentation landing band for `feedcourier.ellery.me` using Paper `#fafafa` background, `#f4f4f5` soft cards with `12px` radius, `1px` `#e4e4e7` borders, and Signal Emerald `#10b981` accents comparing Docker Compose, Single Binary, and Sidecar Local Bot API deployment paths with clear links and copyable terminal snippets."*
  3. **Bilingual Cross-Site Navigation Header**: *"Refine the `64px` sticky translucent navigation bar (`backdrop-filter: blur(12px)`, `1px` `#e4e4e7` bottom hairline) for `feedcourier.com` so the FeedCourier mark, primary links (`Documentation`, `Quick Start`, `Plugins`, `GitHub`), a subtle latest-release pill, and the `999px`-rounded `简体中文` language switcher align cleanly across `1280px` desktop and `390px` mobile viewports."*
