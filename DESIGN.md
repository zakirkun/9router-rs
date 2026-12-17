---
name: 9Router
description: Swiss Signal Dispatch Console for local and self-hosted AI gateway telemetry, routing, and protocol inspection.
colors:
  prussian-petrol: "#0f5c73"
  prussian-petrol-deep: "#0a4759"
  signal-cyan-dark: "#38b6d9"
  emerald-operational: "#0e7a53"
  amber-cooldown: "#b45309"
  rose-degraded: "#be123c"
  violet-combo: "#6d28d9"
  chalk-paper: "#f6f5f1"
  stone-rail: "#eceae2"
  panel-white: "#ffffff"
  panel-wash: "#f1efe8"
  hairline-stone: "#dcd8ce"
  hairline-strong: "#c5c0b4"
  carbon-ink: "#141715"
  slate-ink: "#414843"
  muted-graphite: "#5c645e"
  graphite-canvas-dark: "#0d1011"
  slate-rail-dark: "#121719"
  panel-dark: "#161c1f"
  panel-subtle-dark: "#1c2428"
  hairline-dark: "#252f34"
  ink-light-dark: "#eef2f3"
typography:
  display:
    fontFamily: "'Schibsted Grotesk Variable', 'Schibsted Grotesk', ui-sans-serif, system-ui, -apple-system, sans-serif"
    fontSize: "1.875rem"
    fontWeight: 650
    lineHeight: 1.15
    letterSpacing: "-0.025em"
  headline:
    fontFamily: "'Schibsted Grotesk Variable', 'Schibsted Grotesk', ui-sans-serif, system-ui, -apple-system, sans-serif"
    fontSize: "1.25rem"
    fontWeight: 600
    lineHeight: 1.25
    letterSpacing: "-0.015em"
  title:
    fontFamily: "'Schibsted Grotesk Variable', 'Schibsted Grotesk', ui-sans-serif, system-ui, -apple-system, sans-serif"
    fontSize: "0.9375rem"
    fontWeight: 600
    lineHeight: 1.35
    letterSpacing: "-0.01em"
  body:
    fontFamily: "'Schibsted Grotesk Variable', 'Schibsted Grotesk', ui-sans-serif, system-ui, -apple-system, sans-serif"
    fontSize: "0.875rem"
    fontWeight: 400
    lineHeight: 1.5
    letterSpacing: "0em"
  label:
    fontFamily: "'Schibsted Grotesk Variable', 'Schibsted Grotesk', ui-sans-serif, system-ui, -apple-system, sans-serif"
    fontSize: "0.75rem"
    fontWeight: 550
    lineHeight: 1.25
    letterSpacing: "0.01em"
  mono:
    fontFamily: "'JetBrains Mono Variable', 'JetBrains Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace"
    fontSize: "0.8125rem"
    fontWeight: 500
    lineHeight: 1.45
    letterSpacing: "0em"
rounded:
  xs: "6px"
  sm: "7px"
  md: "8px"
  sheet-subtle: "10px"
  sheet: "12px"
  pill: "9999px"
spacing:
  xs: "4px"
  sm: "8px"
  md: "12px"
  lg: "16px"
  xl: "24px"
  xxl: "32px"
components:
  button-primary:
    backgroundColor: "{colors.prussian-petrol}"
    textColor: "{colors.panel-white}"
    typography: "{typography.label}"
    rounded: "{rounded.md}"
    padding: "8px 14px"
  button-primary-hover:
    backgroundColor: "{colors.prussian-petrol-deep}"
    textColor: "{colors.panel-white}"
  button-secondary:
    backgroundColor: "{colors.panel-white}"
    textColor: "{colors.carbon-ink}"
    typography: "{typography.label}"
    rounded: "{rounded.md}"
    padding: "8px 14px"
  button-ghost:
    backgroundColor: "transparent"
    textColor: "{colors.slate-ink}"
    typography: "{typography.label}"
    rounded: "{rounded.md}"
    padding: "8px 14px"
  button-danger:
    backgroundColor: "rgba(190, 18, 60, 0.1)"
    textColor: "{colors.rose-degraded}"
    typography: "{typography.label}"
    rounded: "{rounded.md}"
    padding: "8px 14px"
  field:
    backgroundColor: "{colors.panel-white}"
    textColor: "{colors.carbon-ink}"
    typography: "{typography.body}"
    rounded: "{rounded.md}"
    padding: "8px 12px"
  pill-operational:
    backgroundColor: "rgba(14, 122, 83, 0.11)"
    textColor: "{colors.emerald-operational}"
    typography: "{typography.label}"
    rounded: "{rounded.pill}"
    padding: "3px 9px"
  pill-cooldown:
    backgroundColor: "rgba(180, 83, 9, 0.11)"
    textColor: "{colors.amber-cooldown}"
    typography: "{typography.label}"
    rounded: "{rounded.pill}"
    padding: "3px 9px"
  pill-degraded:
    backgroundColor: "rgba(190, 18, 60, 0.1)"
    textColor: "{colors.rose-degraded}"
    typography: "{typography.label}"
    rounded: "{rounded.pill}"
    padding: "3px 9px"
  pill-combo:
    backgroundColor: "rgba(109, 40, 217, 0.1)"
    textColor: "{colors.violet-combo}"
    typography: "{typography.label}"
    rounded: "{rounded.pill}"
    padding: "3px 9px"
  sheet:
    backgroundColor: "{colors.panel-white}"
    textColor: "{colors.carbon-ink}"
    rounded: "{rounded.sheet}"
    padding: "16px 20px"
  kbd:
    backgroundColor: "{colors.panel-white}"
    textColor: "{colors.muted-graphite}"
    typography: "{typography.mono}"
    rounded: "{rounded.xs}"
    padding: "2px 6px"
---

# Design System: 9Router

## Overview

**Creative North Star: "The Swiss Signal Dispatch Console"**

9Router is built as a calm, high-density engineering instrument panel rather than a marketing showcase. Every screen—from the public Model Status Board at `/` to the operator dashboard, protocol translator, and usage telemetry tables—borrows the visual discipline of Swiss transit and air-traffic dispatch boards: warm architectural chalk paper in Light mode, matte carbon graphite in Dark mode, crisp 1px hairlines that separate structured zones without drop shadows, and unmistakable status signals that let engineers diagnose provider readiness, cooldown countdowns, and spend in a single scan.

Both Light and Dark themes are first-class citizens tuned for long workstation sessions. Decorative noise—gradient text, ambient glass blur, glowing cards, emoji icons, and marketing eyebrows—is deliberately excluded so live operational data (uptime, model capabilities, cooldown timers, translated wire JSON, token counts, and USD spend) carries the entire visual weight of the interface.

**Key Characteristics:**
- Warm architectural chalk (`#f6f5f1`) paired with stone navigation rails (`#eceae2`) in Light mode, mirrored by deep carbon graphite (`#0d1011`) and slate rails (`#121719`) in Dark mode.
- Single restrained brand accent (Prussian Petrol `#0f5c73` / Signal Cyan `#38b6d9` in dark) reserved strictly for primary actions, focus outlines, and active navigation states.
- Strict semantic separation for gateway signals: Emerald for operational, Amber for cooldown/partial, Rose for degraded/error, and Violet exclusively for multi-model combos.
- Self-hosted variable typography (`Schibsted Grotesk Variable` + `JetBrains Mono Variable`) with mandatory `tabular-nums` alignment on all counters, latencies, token volumes, and USD costs.
- Zero-dependency embedded static output compiled directly into the Rust binary with full air-gapped reliability and instant state transitions (120–160ms).

## Colors

A warm stone-and-graphite neutral foundation anchored by a single Prussian Petrol accent and four strictly reserved operational signal hues.

### Primary
- **Prussian Petrol** (`#0f5c73` light / `#38b6d9` dark): Used for primary call-to-action buttons, active sidebar indicators, focus rings, input carets, and the brand mark container. Hover shifts to **Prussian Petrol Deep** (`#0a4759` light / `#5ac7e6` dark). Soft translucent fills (`rgba(15, 92, 115, 0.1)` light / `rgba(56, 182, 217, 0.14)` dark) tint selected filter chips, text selection, and focus halos.

### Secondary
- **Emerald Operational** (`#0e7a53` light / `#34d399` dark): Strictly reserved for healthy providers, active connections, live SSE stream dots, and passing model pings.
- **Amber Cooldown** (`#b45309` light / `#f59e0b` dark): Strictly reserved for rate-limited models in cooldown, partial provider availability, and cautionary configuration states.
- **Rose Degraded** (`#be123c` light / `#fb7185` dark): Strictly reserved for errored accounts, degraded routes, failed test pings, and destructive confirmation buttons.

### Tertiary
- **Violet Combo** (`#6d28d9` light / `#a78bfa` dark): Strictly reserved for multi-model combo routes (`fallback`, `round-robin`, `smart`, `fusion`) so operators distinguish composite pipelines from single-provider models instantly.

### Neutral
- **Chalk Paper / Carbon Graphite Canvas** (`#f6f5f1` light / `#0d1011` dark): Primary page canvas behind data sheets.
- **Stone Rail / Slate Rail** (`#eceae2` light / `#121719` dark): Persistent structural navigation sidebar and subtle chrome separation.
- **Panel White / Panel Dark** (`#ffffff` light / `#161c1f` dark): Elevated primary data sheets, tables, modals, and form fields.
- **Panel Wash / Panel Subtle Dark** (`#f1efe8` light / `#1c2428` dark): Recessed metric tiles, table headers, code snippet strips, and secondary button hover fills.
- **Hairline Stone / Hairline Dark** (`#dcd8ce` light / `#252f34` dark): Default 1px structural borders separating sheets, inputs, and table rows; strengthens to **Hairline Strong** (`#c5c0b4` light / `#35434a` dark) on hover and keyboard keycaps.
- **Carbon Ink / Crisp Light Ink** (`#141715` light / `#eef2f3` dark): Primary headings, model IDs, metric numbers, and active body copy.
- **Slate Ink / Cool Secondary Ink** (`#414843` light / `#adbac0` dark): Secondary descriptions, table metadata, and inactive navigation labels.
- **Muted Graphite / Steel Subtle** (`#5c645e` light / `#83939b` dark): Placeholders, timestamps, keycap hints, and secondary captions (maintaining ≥4.5:1 WCAG AA contrast).

### Named Rules
**The Signal Purity Rule.** Emerald, Amber, Rose, and Violet are diagnostic instruments, never decorative paint. Never color an ordinary button, card header, or marketing badge with a status hue unless it directly reflects live operational state or combo routing.

**The Single Accent Rule.** Prussian Petrol (Signal Cyan in Dark mode) occupies no more than 10% of any viewport. Its restraint makes primary controls, selected filters, and keyboard focus unmistakable.

## Typography

**Display Font:** Schibsted Grotesk Variable (fallback: `ui-sans-serif, system-ui, -apple-system, sans-serif`)
**Body Font:** Schibsted Grotesk Variable (fallback: `ui-sans-serif, system-ui, -apple-system, sans-serif`)
**Label/Mono Font:** JetBrains Mono Variable (fallback: `ui-monospace, SFMono-Regular, Menlo, Consolas, monospace`)

**Character:** Schibsted Grotesk brings crisp Nordic editorial clarity with high x-height and open apertures (`cv02`, `cv03`, `cv04`, `cv11`), while JetBrains Mono anchors model identifiers, API routes, wire JSON payloads, cURL snippets, and tabular counters with mechanical precision. Both variable font families are self-hosted via `@fontsource-variable` so offline and air-gapped gateways render identically with zero external font requests.

### Hierarchy
- **Display** (`650` weight, `1.875rem` / 30px, `1.15` line-height, `-0.025em` tracking): Primary page titles on the Model Status Board and login header.
- **Headline** (`600` weight, `1.25rem` / 20px, `1.25` line-height, `-0.015em` tracking): Dashboard view headers and prominent KPI figures.
- **Title** (`600` weight, `0.9375rem` / 15px, `1.35` line-height, `-0.01em` tracking): Section sheet headers, slide-over drawer titles, and provider group headings.
- **Body** (`400` weight, `0.875rem` / 14px, `1.5` line-height): Standard operator copy, form controls, descriptions, and empty-state guidance (max measure ~68ch in prose).
- **Label** (`550` weight, `0.75rem` / 12px, `1.25` line-height, `+0.01em` tracking): Form labels, table column headers, filter pills, and status badges.
- **Mono** (`500` weight, `0.8125rem` / 13px, `1.45` line-height): Model IDs (`claude/claude-sonnet-4-5`), endpoints (`/v1/chat/completions`), keyboard shortcuts (`Ctrl K`), cooldown timers, token/cost readouts, and translated JSON payloads.

### Named Rules
**The Tabular Telemetry Rule.** Every numeric counter—uptime, latency in ms, context window size, token count, request volume, and USD spend—must apply `font-variant-numeric: tabular-nums` so live SSE updates and countdown ticks never shift column alignment.

**The No-Kicker Rule.** Page and section headings lead directly with the real noun or operational title. Never stack decorative uppercase eyebrows or marketing kickers above headings.

## Layout

9Router uses two disciplined spatial shells on a 4px / 8px spacing rhythm (`4px`, `8px`, `12px`, `16px`, `24px`, `32px`):

- **Public Model Status Board (`/`):** A full-width sticky dispatch top bar (`max-w-7xl` / 1280px centered container with `16px` mobile / `24px` desktop horizontal gutters) over a compact gateway health strip (4 tabular KPI counters), a scrollable horizontal provider health rail, a sticky filter/capability bar, a dense searchable Model Status table, and a 2-column Quick-Connect Endpoints strip below. Selecting any model opens a right-anchored slide-over inspector drawer (`max-w-xl`) without losing scroll or filter context.
- **Operator Dashboard (`/dashboard/*`):** A fixed left structural navigation rail (`240px` width on `lg:` ≥1024px) grouped into *Monitor*, *Routing*, and *Tools & Access*, paired with a sticky top utility header (`56px` height) carrying the `Ctrl+K` Command Palette trigger, live SSE telemetry indicator, locale selector, theme toggle, and sign-out control. Main workspace content flows inside a responsive fluid container with hairline data sheets and `16px–24px` vertical cadence.
- **Mobile Behavior (`<1024px`, verified at `390×844`):** The sidebar rail collapses off-canvas (`-translate-x-full invisible pointer-events-none` when closed) into a dismissible slide-out drawer with backdrop; filter strips wrap or scroll cleanly inside bounded containers so the root document has zero horizontal overflow (`scrollWidth <= clientWidth`).

## Elevation & Depth

9Router is **flat-by-default with tonal surface layering and 1px hairline borders**. Depth is communicated through three distinct background luminance steps—Canvas (`#f6f5f1` / `#0d1011`), Structural Rail (`#eceae2` / `#121719`), and Data Sheet (`#ffffff` / `#161c1f`)—separated by crisp `1px` borders (`#dcd8ce` / `#252f34`) rather than blurred drop shadows.

### Shadow Vocabulary
- **Focus Ring Halo** (`box-shadow: 0 0 0 3px var(--theme-accent-soft)`): Applied exclusively to focused text inputs and select fields alongside a `1px` accent border.
- **Overlay Surface Lift** (`box-shadow: 0 20px 50px rgba(0, 0, 0, 0.24)`): Reserved strictly for floating overlays above page backdrops—the `Ctrl+K` Command Palette dialog, slide-over Model Inspector drawer, and toast notifications.

### Named Rules
**The Hairline-Over-Shadow Rule.** Primary workspace sheets, metric tiles, and cards never use drop shadows at rest. Hierarchy comes from tonal contrast (`canvas` → `panel` → `panel-subtle`) and `1px` structural borders.

**The No-Nested-Chrome Rule.** Avoid stacking bordered cards inside bordered cards. Use flat hairline dividers (`border-t`) or subtle recessed rows (`panel-subtle`) inside a single workspace sheet.

## Shapes

Corners follow a restrained, concentric technical geometry without harsh sharp edges or bubbly pill cards:

- **Workspace Sheets:** Gently rounded architectural corners (`12px` / `0.75rem`) with `1px` solid hairline strokes.
- **Recessed Sub-Panels & Code Wells:** Tighter nested corners (`10px` / `0.625rem`) so inset containers read concentrically inside `12px` sheets.
- **Buttons & Form Inputs:** Crisp utilitarian corners (`8px` / `0.5rem`), stepping down to `7px` (`0.4375rem`) for compact (`btn-sm`) table actions and `6px` (`0.35rem`) for keyboard keycaps (`kbd`).
- **Status Pills & Live Signal Dots:** Full capsule (`9999px`) reserved exclusively for compact semantic badges (`pill-*`) and 6px status dots, keeping them visually distinct from rectangular action buttons.

## Components

Every component is crisp, tactile, and keyboard-accessible, transitioning color and border states within `120–150ms ease` and honoring `prefers-reduced-motion: reduce`.

### Buttons
- **Shape:** Crisp technical rectangle (`8px` radius; `7px` for compact `btn-sm`), `font-weight: 550`, `13px` (`12px` compact), `whitespace: nowrap`, with a subtle `0.5px` downward press tactile response on `:active`.
- **Primary:** Prussian Petrol fill (`#0f5c73` light / `#38b6d9` dark) with high-contrast accent ink (`#ffffff` / `#071317`), `8px 14px` padding, shifting to Prussian Petrol Deep (`#0a4759` / `#5ac7e6`) on hover.
- **Secondary:** Panel background (`#ffffff` / `#161c1f`), Carbon/Light ink, `1px` hairline border that intensifies to `border-strong` on hover with a subtle `panel-subtle` wash.
- **Ghost:** Transparent fill with secondary ink, revealing a `panel-subtle` wash and primary ink on hover; used for icon utilities and quiet toolbar controls.
- **Danger:** Soft rose tint (`rgba(190, 18, 60, 0.1)`), Rose Degraded ink, and 30% rose hairline border for destructive actions (revoking API keys, deleting connections, resetting databases).

### Chips / Status Pills
- **Style:** Full capsule (`9999px` radius), `3px 9px` padding, `11.5px` (`0.72rem`) medium-semibold text paired with a `6px` solid leading signal dot.
- **State:** Four semantic variants (`pill-operational`, `pill-cooldown`, `pill-degraded`, `pill-combo`), an interactive accent variant (`pill-accent`), and a neutral bordered variant (`pill-neutral`). Live gateway pills optionally apply a gentle 2.2s opacity pulse (`signal-live`) on the dot only.

### Cards / Containers
- **Corner Style:** `12px` (`0.75rem`) for `.sheet` primary containers; `10px` (`0.625rem`) for `.sheet-subtle` inset strips and code panels.
- **Background:** Panel surface (`#ffffff` / `#161c1f`) over Canvas (`#f6f5f1` / `#0d1011`).
- **Shadow Strategy:** Flat at rest (see Elevation & Depth).
- **Border:** `1px solid` hairline (`#dcd8ce` / `#252f34`), never one-sided thick accent stripes on rounded edges.
- **Internal Padding:** `16px` compact (`p-4`) to `20px–24px` (`p-5`/`p-6`) standard workspace sheets.

### Inputs / Fields
- **Style:** Full-width `8px` radius, `1px` hairline border, panel fill, `8px 12px` padding, `14px` text, muted placeholder, and accent-colored text caret.
- **Focus:** Border shifts to Prussian Petrol (`#0f5c73` / `#38b6d9`) with a `3px` soft accent halo (`0 0 0 3px var(--theme-accent-soft)`).
- **Disabled:** `55%` opacity with `not-allowed` cursor and suppressed hover border shifts.

### Navigation
- **Style:** `240px` persistent structural rail tinted with Stone Rail (`#eceae2` / `#121719`) and bounded by a right `1px` hairline. Links use `13px` medium text with `16px` inline monochrome SVG icons grouped under subtle section labels (*Monitor*, *Routing*, *Tools & Access*).
- **States:** Inactive links sit in secondary ink; hover applies a subtle surface wash; active routes adopt soft accent fill + Prussian Petrol/Cyan ink and `600` weight. On mobile (`<1024px`), navigation slides smoothly from the left over a 50% backdrop and becomes `invisible pointer-events-none` when closed so hidden controls cannot intercept taps.

### Model Status Board & Slide-Over Inspector
- **Signature Component:** Dense, live-updating telemetry table pairing monospace model IDs, provider badges, capability tags (`Vision`, `Tools`, `Reasoning`, `PDF`), context window sizes (`tabular-nums`), and real-time status pills with live cooldown countdowns. Clicking any row opens a right-anchored slide-over inspector drawer displaying provider readiness, combo membership, ready-to-copy OpenAI/Anthropic/cURL wire snippets (`CodeSnippetPanel`), and an authenticated one-click live ping control.

### Provider & Model Marks
- **Source:** The official 9Router brand logos (`/providers/*.png|svg`, embedded from the reference `public/` folder), resolved by the gateway (`icon`, `providerIcon` on `/api/public/status`) or by `ProviderIcon.svelte` on dashboard pages.
- **Sizing:** 14–16px inline beside provider names in tables and chips, 20–22px as row leaders, 36px in the inspector header. Corner radius scales at ~24% of the mark size.
- **Fallback:** When no mark ships, a two-letter monospace monogram sits on a `panel-subtle` tile with a hairline border, never an emoji or generic glyph.
- **Combos:** Composite routes use the Violet Combo layers glyph on a `combo-soft` tile instead of any single provider's logo.
- **Dark mode:** Marks sit on a light `#f2f4f4` chip with 2px padding so black-on-transparent logos stay legible on carbon surfaces.

## Do's and Don'ts

### Do:
- **Do** use `tabular-nums` (`.tnum`) on every live counter, latency readout, token total, context size, and USD figure so updates never jitter horizontally.
- **Do** preserve strict first-class Light (`#f6f5f1`) and Dark (`#0d1011`) parity by authoring components exclusively against semantic `--theme-*` / Tailwind theme tokens.
- **Do** keep semantic signal colors strictly diagnostic: Emerald = operational, Amber = cooldown/partial, Rose = degraded/error, Violet = combo.
- **Do** surface real gateway state directly from SQLite and live endpoints (`/api/public/status`, `/api/usage/stream`, `/api/models`), keeping raw credentials, API keys, and cookies redacted.
- **Do** pair every interactive control with explicit hover, `focus-visible`, active, disabled, loading, empty, and error states, respecting `prefers-reduced-motion: reduce`.
- **Do** keep copy concise and fluid without fixed pixel widths so all 13 `/api/locale` languages fit cleanly without truncation.

### Don't:
- **Don't** add gradient text, ambient glassmorphism blur, neon glow effects, or drop shadows on resting workspace sheets.
- **Don't** stack decorative uppercase eyebrows or marketing kickers above page or card headings.
- **Don't** place one-sided thick colored accent bars on the edge of rounded containers or cards.
- **Don't** use raw emoji as UI icons; use crisp monochrome 1.75px–2px stroke inline SVGs from `Icon.svelte`.
- **Don't** load remote fonts, external icon CDNs, or unbundled third-party scripts—the entire dashboard must remain self-contained inside the embedded Rust binary.
- **Don't** nest bordered cards inside bordered cards or force mobile viewports (`390px`) into horizontal page scroll.
