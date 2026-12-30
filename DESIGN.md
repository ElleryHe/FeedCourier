# Design System: FeedCourier WebUI Console

> **Scope**: This specification governs the **FeedCourier WebUI Console** (`web/`, React 19 + TypeScript + Tailwind CSS v4). It intentionally excludes the VitePress documentation site (`docs/`) and the standalone marketing portal (`feedcourier-site`).

## 1. Visual Theme & Atmosphere

FeedCourier is a self-hosted RSS, Atom, and JSON Feed delivery console built for technical operators who value speed, legibility, and operational honesty over marketing polish.

- **Aesthetic & Materiality**: Crisp, monochrome **operational telemetry** inspired by modern developer consoles and precision CLI dashboards. Clean hairline borders (`1px`), flat high-contrast surfaces, and micro-shadows (`shadow-2xs`) create structural clarity without decorative blur, floating glass panels, or marketing gradients.
- **Surface Polarity (Light Default + First-Class Dark Mode)**:
  - **Light Theme (Canonical Baseline)**: Cool neutral **Paper Canvas (`#fafafa`)** paired with **Pure White (`#ffffff`)** cards and a fixed left navigation rail, separated by subtle **`#e4e4e7`** hairlines.
  - **Dark Theme (`.dark` class on `<html>`)**: Deep **Obsidian Zinc (`#09090b`)** canvas with **Carbon Surface (`#18181b`)** containers and **`#27272a`** borders. Users switch between `System`, `Light`, and `Dark` modes via the sidebar footer (`fc-theme` in `localStorage`).
- **Information Density**: Deliberately compact (`12px`–`14px` primary scale) so operators can scan feed health, outbox pipeline counts, channel cooldowns, and delivery diagnostics on a single `1280×800` desktop viewport without excessive scrolling.
- **Brand Restraint**: Primary actions use **Ink Charcoal (`#18181b`)** in light mode (inverting to `#f4f4f5` in dark mode) rather than a saturated accent color. **Signal Emerald (`#10b981` / `#059669`)** is reserved for the FeedCourier vector mark, active navigation icon indicators, dark-mode toggle switches, and healthy/delivered status cues.

## 2. Color Palette & Roles

All colors map directly to Tailwind CSS v4's `zinc`, `emerald`, `amber`, `rose`, and `sky` scales as used in `web/index.html`, `web/src/index.css`, and `web/src/components/`.

### Primary Foundation (Light / Dark)
- **Paper Canvas (`#fafafa` / `zinc-50`)** · Dark: **Obsidian Zinc (`#09090b` / `zinc-950`)** — Root page background and inset metric wells inside cards.
- **Pure White (`#ffffff`)** · Dark: **Carbon Surface (`#18181b` / `zinc-900`)** — Elevated cards, fixed sidebar rail, modals, toasts, and form input fills (`zinc-950` for dark inputs).
- **Subtle Fill (`#f4f4f5` / `zinc-100`)** · Dark: **Graphite Fill (`#27272a` / `zinc-800`)** — Secondary buttons, neutral badges, tag chips, hover surfaces, and version pills.
- **Structural Hairline (`#e4e4e7` / `zinc-200`)** · Dark: **Carbon Border (`#27272a` / `zinc-800`)** — `1px` dividers across sidebar, cards, tables, modals, and inputs (strengthened to `#d4d4d8` / `#3f3f46` on hover).

### Accent & Interactive
- **Ink Charcoal (`#18181b` / `zinc-900`)** · Dark: **Chalk White (`#f4f4f5` / `zinc-100`)** — Primary button fill, active navigation item fill, light-mode active switch track, and text selection background. Hover shifts to `#27272a` (`zinc-800`) / `#e4e4e7` (`zinc-200`).
- **Signal Emerald (`#10b981` / `emerald-500`, `#059669` / `emerald-600`, `#34d399` / `emerald-400`)** — Brand mark pulse, active sidebar icon accent (`emerald-400` on light active dark pill; `emerald-600` on dark active light pill), dark-mode active `Switch` track, and contextual first-run onboarding accent (`emerald-50/50` + `emerald-200/80`).
- **Focus Ring (`#a1a1aa` / `zinc-400`)** — `2px` keyboard focus ring (`focus-visible:ring-2 focus-visible:ring-zinc-400`, or `ring-zinc-400/25` paired with `border-zinc-500` on text inputs).

### Typography & Text Hierarchy
- **Primary Ink (`#18181b` / `zinc-900`)** · Dark: **Primary Chalk (`#f4f4f5` / `zinc-100`)** — Page headings, card titles, KPI values, and active copy.
- **Secondary Slate (`#52525b` / `zinc-600`, `#3f3f46` / `zinc-700`)** · Dark: **Secondary Mist (`#d4d4d8` / `zinc-300`)** — Form labels, nav labels, ghost button text, and body paragraphs.
- **Muted Metadata (`#71717a` / `zinc-500`, `#a1a1aa` / `zinc-400`)** · Dark: **Muted Ash (`#a1a1aa` / `zinc-400`, `#71717a` / `zinc-500`)** — Subtitles, field hints, timestamps, uppercase section eyebrows, placeholders, and inactive icons.

### Functional Status States
- **Healthy / Delivered — Emerald**: Text `#047857` (`emerald-700`) / `#34d399` (`emerald-400`), soft badge fill `#ecfdf5` (`emerald-50`) / `#022c22` (`emerald-950/60`), inset ring `emerald-600/20` / `emerald-500/30`.
- **Warning / Retrying / Backoff / Cooldown — Amber**: Text `#92400e` (`amber-800`) / `#fcd34d` (`amber-300`), soft fill `#fffbeb` (`amber-50`) / `#451a03` (`amber-950/60`), border `#fcd34d` (`amber-300`) / `amber-900/60`. Used for paused queue banner, channel rate-limit cooldowns, and delivered-with-warnings badges.
- **Danger / Dead-Letter / Circuit Open / Error — Rose**: Text `#be123c` (`rose-700`) / `#fda4af` (`rose-300`), destructive CTA fill `#e11d48` (`rose-600`, hover `#be123c`), soft alert surface `#fff1f2` (`rose-50/50`) / `#4c0519` (`rose-950/20`), alert border `#fecdd3` (`rose-200`) / `rose-900/60`, sidebar unread alert dot `#f43f5e` (`rose-500`).
- **In-Flight / Info / Delivering — Sky**: Text `#0369a1` (`sky-700`) / `#38bdf8` (`sky-400`), soft badge fill `#f0f9ff` (`sky-50`) / `#082f49` (`sky-950/60`), inset ring `sky-600/20`.

## 3. Typography Rules

Defined in `web/src/index.css` (`@layer base`) with antialiased font smoothing enabled globally.

### Typeface Families
- **UI Sans (`--font-sans`)**: `"Inter", -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans SC", sans-serif` — Clean geometric grotesk for all headings, navigation, forms, and bilingual EN / 简体中文 copy.
- **Telemetry Monospace (`--font-mono`)**: `"JetBrains Mono", "SFMono-Regular", ui-monospace, Menlo, Monaco, Consolas, "Liberation Mono", monospace` — Strictly reserved for numeric KPI counters, timestamps/durations, feed URLs, regex/filters, version badges, license tags, HTTP status codes, MCP tokens, and diagnostic logs.

### Type Scale & Hierarchy
| Role | Tailwind Class | Size / Weight | Tracking / Case | Usage |
| :--- | :--- | :--- | :--- | :--- |
| **KPI Readout (Primary)** | `font-mono text-2xl font-bold tracking-tight` | `24px` / `700` | `-0.025em` | Feed health counters (`Active`, `Backoff`, `Circuit Open`, `Paused`) |
| **KPI Readout (Pipeline)** | `font-mono text-xl font-bold` | `20px` / `700` | Normal | Outbox task pipeline counters (7-column strip) |
| **Page Heading (`h1`)** | `text-lg font-bold tracking-tight` | `18px` / `700` | `-0.025em` | Top-level view headers (`Overview`, `Feeds`, `Channels`, `Routes`, `Outbox`, `Settings`) |
| **Modal Heading (`h2`)** | `text-base font-semibold` | `16px` / `600` | Normal | Dialog and confirmation headers |
| **Card Title (`h3`)** | `text-sm font-semibold tracking-tight` | `14px` / `600` | `-0.025em` | Card headers, empty state titles, brand wordmark |
| **Body & Controls** | `text-sm font-normal` / `font-medium` | `14px` / `400–500` | Normal | Inputs, selects, textareas, medium buttons, toast titles |
| **Section Eyebrow (`h2`)** | `text-xs font-semibold tracking-wider uppercase` | `12px` / `600` | `+0.05em` / UPPERCASE | Overview section labels (`SUBSCRIPTION HEALTH`, `OUTBOX PIPELINE`) |
| **Dense UI & Labels** | `text-xs font-medium` / `font-normal` | `12px` / `400–600` | Normal | Form labels, hints, badges, small buttons, sidebar nav titles, descriptions, footer |
| **Micro Telemetry** | `text-[11px]` / `text-[10px]` | `11px`–`10px` / `400–600` | Normal | Sidebar subtitles, alert count pills, tag suggestions, version & license chips, diagnostic excerpts |

## 4. Component Stylings

Core primitives live in `web/src/components/ui/primitives.tsx`, `web/src/components/ui/toast.tsx`, `web/src/components/ui/ErrorBoundary.tsx`, and `web/src/components/layout/AppShell.tsx`. Iconography uses **Lucide React** (`14px` `h-3.5 w-3.5` inside compact controls, `16px` `h-4 w-4` in nav/cards, `20px` `h-5 w-5` in empty states/alerts).

### Core Primitives
- **Buttons (`Button`)**: `rounded-md` (`6px`), `font-medium`, inline-flex with `Loader2` spinner when `loading`.
  - Sizes: `sm` (`h-8 px-2.5 text-xs gap-1.5`), `md` (`h-9 px-3.5 text-sm gap-2`), `lg` (`h-10 px-4 text-sm gap-2`), `icon` (`h-8 w-8`).
  - Variants: `primary` (solid Ink Charcoal + `shadow-xs`), `secondary` (`zinc-100` / `zinc-800` subtle fill), `outline` (`1px` hairline border + white/`zinc-900` fill), `ghost` (borderless hover tint), `destructive` (solid `rose-600`).
- **Cards (`Card`)**: `rounded-xl` (`12px`), `border border-zinc-200/90 bg-white shadow-2xs` (dark: `border-zinc-800 bg-zinc-900`). Header uses `px-5 pt-5 pb-3` (`20px` horizontal), content uses `px-5 pb-5`.
- **Badges (`Badge`)**: Structured rectangular chips (`rounded-md` `6px`, `px-2 py-0.5 text-xs font-medium whitespace-nowrap`) — never floating pills. Semantic variants (`success`, `warning`, `danger`, `info`) combine a pale tinted fill with `ring-1 ring-inset`. `mono` variant applies `font-mono` over `zinc-100`/`zinc-800/90`.
- **Form Controls (`Input`, `Select`, `Textarea`, `TagInput`, `Switch`)**:
  - `Input` / `Select`: `h-9` (`36px`), `rounded-md`, `border-zinc-200 bg-white px-3 py-1.5 text-sm`, dark `border-zinc-800 bg-zinc-950`. Focus shifts border to `zinc-500` with `ring-2 ring-zinc-400/25`.
  - `Label` (`text-xs font-medium`) sits directly above controls; `FieldHint` (`text-xs text-zinc-500`) and `FieldError` (`role="alert"`, `text-xs font-medium text-rose-600`, auto-scrolled into view) sit beneath.
  - `TagInput`: Wraps inline `rounded` removable pills + borderless text input + dashed `+ suggestion` chips underneath.
  - `Switch`: Compact `h-5 w-9` (`20×36px`) `rounded-full` toggle (`bg-zinc-900` light / `bg-emerald-500` dark when checked).
- **Modals & One-Time Secret Guards (`Modal`, `ConfirmDialog`)**: Centered portal over `bg-zinc-950/50 backdrop-blur-[2px]`, `rounded-xl`, `shadow-2xl`, `max-h-[90vh]`, divided into fixed header (`px-5 py-4`), scrollable body, and right-aligned footer (`px-5 py-3.5`). Critical one-time secret modals (TOTP recovery codes, MCP bearer tokens) set `dismissible={false}` — hiding the close icon and blocking Escape/backdrop dismissal until explicit acknowledgement.
- **Navigation Shell (`AppShell`)**:
  - Desktop (`lg:` `>= 1024px`): Fixed `w-60` (`240px`) left sidebar with brand header (`FeedCourierMark` SVG + title/subtitle), 7 two-line navigation items (`Overview`, `Feeds`, `Channels`, `Routes`, `Plugins`, `Outbox`, `Settings`), and a 3-button bottom utility stack (`Language`, `Theme`, `Sign out`).
  - Active nav item renders as an inverted `rounded-lg` block (`bg-zinc-900 text-white` / dark `bg-zinc-100 text-zinc-950`) with a Signal Emerald icon. Circuit-open feeds and dead-letter tasks surface as compact `rounded-full bg-rose-500 font-mono text-[10px]` count pills on `Feeds` and `Outbox`.
- **Feedback & Fault Tolerance (`ToastProvider`, `QueryErrorState`, `ErrorBoundary`, `EmptyState`)**:
  - Toasts stack at `fixed right-4 bottom-4` (`max-w-sm`, `rounded-lg`, `shadow-lg`, tone-tinted `1px` border).
  - Query errors render `QueryErrorState` (card or inline Rose banner with `AlertTriangle` + explicit `Retry` button) so failed fetches never look like zero-data states.
  - Empty states use a dashed border container (`rounded-xl border-dashed border-zinc-200 bg-zinc-50/50 px-6 py-12`) with a `40×40px` icon tile, concise copy, and contextual primary/prerequisite action CTA.

### Domain-Specific Components
- **Telemetry Metric Tiles & 7-State Outbox Strip (`OverviewView`)**: Interactive `rounded-xl` stat cards that deep-link into pre-filtered `Feeds` or `Outbox` views (`grid-cols-2 sm:grid-cols-4` for feed health; `grid-cols-2 sm:grid-cols-4 lg:grid-cols-7` for outbox lifecycle states). The `Dead Letter` tile highlights with `border-rose-300 bg-rose-50/40` whenever its count exceeds `0`.
- **Contextual Getting-Started Checklist & AGPL Compliance Footer**: On incomplete setups (`< 3` of Feeds / Channels / Routes), Overview surfaces a soft Emerald-tinted 3-step checklist card with `X/3` completion badge and step-by-step CTAs while collapsing all-zero telemetry. Every view (including `AuthGateView`) terminates with a persistent `ComplianceFooter` displaying `FeedCourier`, monospaced `v0.3.x`, `AGPL-3.0`, and the source repository link.

## 5. Layout Principles

- **Canonical Desktop Viewport**: Designed and captured at `1280×800`.
- **Shell Geometry**: Fixed `240px` (`w-60`) left sidebar on `lg+` (`>= 1024px`); main content column (`flex-1 lg:pl-60`) centers its inner container at `max-w-6xl` (`1152px`) with `px-4 py-6 sm:px-6 lg:px-8` (`16px` / `24px` / `32px`).
- **Spatial Grid & Rhythm**: Strict `4px` / `8px` spacing scale:
  - Vertical section spacing: `space-y-6` (`24px`) between major page sections; `space-y-2.5` (`10px`) between section eyebrow and card grid.
  - Card & grid gutters: `gap-3` (`12px`) for dense metric strips; `gap-4` (`16px`) for 2–3 column operational panels (`lg:grid-cols-3` on Overview bottom row).
  - Internal card padding: `20px` (`px-5`) horizontally, `16px`–`20px` vertically; compact tiles use `14px`–`16px` (`p-3.5` / `p-4`).
- **Responsive Breakpoints**:
  - `< 640px` (mobile): 2-column metric grids, single-column detail cards, stacked action bars.
  - `sm` (`>= 640px`): 4-column metric strips, horizontal page header toolbars.
  - `lg` (`>= 1024px`): Sidebar docks permanently on the left (mobile sticky header hides), Outbox strip expands to 7 columns, and Overview telemetry cards align into a 3-column grid.
- **Scrollbars**: Custom `6px` minimal thumb (`rgba(161, 161, 170, 0.45)`, pill radius) over transparent track for quiet visual density.

## 6. Design System Notes for Stitch Generation

- **Atmosphere Keywords**: Monochrome Zinc operational console, crisp hairline borders, Paper White (`#fafafa`) canvas with Pure White (`#ffffff`) cards, Ink Charcoal (`#18181b`) primary actions, restrained Signal Emerald (`#10b981`) brand pulse, high-density Inter + JetBrains Mono telemetry, zero decorative clutter.
- **Canonical Palette Summary**:
  - Surfaces: Paper Canvas `#fafafa`, Pure White `#ffffff`, Subtle Fill `#f4f4f5`, Hairline `#e4e4e7` (Dark: `#09090b`, `#18181b`, `#27272a`)
  - Ink & Primary CTA: Ink Charcoal `#18181b`, Secondary Slate `#52525b`, Muted Metadata `#71717a`
  - Brand & Semantic: Signal Emerald `#10b981` / `#059669`, Warning Amber `#d97706` / `#fffbeb`, Alert Rose `#e11d48` / `#fff1f2`, In-Flight Sky `#0284c7` / `#f0f9ff`
- **Strict Visual Guardrails (Avoid)**:
  - Do NOT use bright blue/indigo primary CTA buttons, marketing hero gradients, glassmorphic floating cards, or large decorative illustrations.
  - Do NOT turn status badges into `rounded-full` pills; keep badges as `rounded-md` rectangular chips with subtle `1px` inset rings.
  - Always preserve the `240px` left sidebar with two-line navigation items (`Overview`, `Feeds`, `Channels`, `Routes`, `Plugins`, `Outbox`, `Settings`) and the slim AGPL `ComplianceFooter`.
- **Component Prompts for Future Stitch Screens**:
  1. **Outbox Dead-Letter Triage Bar & Table**: *"Design a high-density Outbox delivery table inside the FeedCourier `1280×800` monochrome Zinc console (`#fafafa` canvas, `#ffffff` `rounded-xl` cards, `1px` `#e4e4e7` borders). Include a compact top filter toolbar (`h-9` status select, route filter, search input, and Ink Charcoal `#18181b` primary queue pause/resume action), rectangular `rounded-md` semantic status chips (`Delivered` Emerald, `Retrying` Amber, `Dead Letter` Rose), monospaced timestamps and HTTP status codes in `JetBrains Mono`, and safe batch-triage controls (`Retry`, `Ignore`, `Delete`) with explicit confirmation."*
  2. **Feed Subscription Diagnostics Card**: *"Create a Feeds list view on the FeedCourier console featuring a 4-state health filter strip, `36px` search and sort toolbar, and compact subscription rows displaying feed title, `JetBrains Mono` URL, poll interval chip (`15m`), `rounded-md` health badge (`Active` Emerald / `Backoff` Amber / `Circuit Open` Rose), and inline ghost icon actions for Preview, Poll Now, Edit, and Pause."*
  3. **Settings & Security Confirmation Modal**: *"Design a centered `rounded-xl` non-dismissible one-time secret modal over a `zinc-950/50` backdrop for issuing a new FeedCourier MCP Bearer Token: crisp `#ffffff` surface, `1px` `#e4e4e7` header/footer dividers, warning Amber callout box explaining the secret is shown once, monospaced copyable token block on `#fafafa` surface, and an Ink Charcoal `#18181b` acknowledgement button."*
