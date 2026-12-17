# PORTING.md — Strict source-faithful port of the 9router dashboard to SvelteKit

**Rule zero: never invent. Copy the reference, translate only what the framework forces.**
The reference (`_reference_9router/src/**`) is the single source of truth for every page,
component, class name, text string, icon, layout, API call, request body, state transition,
polling interval, toast message and error handling path. If something is not in the
reference file you are porting, it does not go in the Svelte file.

## 1. File mapping (deterministic — every agent uses the same paths)

| Reference | SvelteKit (`web/`) |
|---|---|
| `src/app/globals.css` | `src/app.css` (verbatim; only the two path fixes in §4) |
| `src/app/layout.js` | `src/app.html` + `src/routes/+layout.svelte` |
| `src/app/page.js` (redirect `/dashboard`) | `src/routes/+page.svelte` (`goto('/dashboard', { replaceState: true })`) |
| `src/app/(dashboard)/layout.js` | `src/routes/dashboard/+layout.svelte` (wraps `DashboardLayout`) |
| `src/app/(dashboard)/dashboard/<path>/page.js` | `src/routes/dashboard/<path>/+page.svelte` |
| `src/app/(dashboard)/dashboard/<path>/FooClient.js` (or any colocated component) | `src/routes/dashboard/<path>/FooClient.svelte` (same name, same folder) |
| `src/app/(dashboard)/dashboard/<path>/components/Foo.js` | `src/routes/dashboard/<path>/components/Foo.svelte` |
| colocated non-JSX helper `foo.js` | same folder, `foo.js` (verbatim copy) |
| `[id]` / `[kind]` / `[toolId]` segments | identical segment names |
| `src/app/login/page.js`, `callback/page.js`, `landing/**` | `src/routes/login/+page.svelte`, `src/routes/callback/+page.svelte`, `src/routes/landing/**` |
| `src/shared/components/Foo.js` | `src/lib/shared/components/Foo.svelte` |
| `src/shared/components/layouts/Foo.js` | `src/lib/shared/components/layouts/Foo.svelte` |
| `src/shared/components/index.js` | `src/lib/shared/components/index.js` (re-exports `.svelte` defaults with the same names) |
| `src/shared/hooks/useFoo.js` | `src/lib/shared/hooks/useFoo.svelte.js` (runes version, same exported name/signature where possible) |
| `src/shared/utils/*.js`, `src/shared/constants/*.js` | `src/lib/shared/utils/*.js`, `src/lib/shared/constants/*.js` (**verbatim**, already copied) |
| `src/store/*.js` | `src/lib/store/*.js` (**verbatim**, `zustand` is shimmed — see §3) |
| `src/i18n/{config,preference,runtime}.js` | `src/lib/i18n/*.js` (**verbatim**) ; `RuntimeI18nProvider.js` → `src/lib/i18n/RuntimeI18nProvider.svelte` |
| `open-sse/**` modules imported by the UI | `src/lib/open-sse/**` (**verbatim**, import specifier `open-sse/...` still works via Vite alias) |
| `public/**` | `static/**` (verbatim, already copied) |
| `src/app/fonts/material-symbols-outlined.woff2` | `src/lib/fonts/material-symbols-outlined.woff2` |

Import specifier rewrites (only these): `@/shared/` → `$lib/shared/`, `@/store/` → `$lib/store/`,
`@/i18n/` → `$lib/i18n/`. `open-sse/...` stays as-is. A `.js` component import becomes the
`.svelte` path (`import Button from "$lib/shared/components/Button.svelte"`), or keep the barrel:
`import { Button, Card } from "$lib/shared/components"`.

## 2. React → Svelte 5 translation rules (mechanical)

- **Markup:** copy JSX element-by-element. `className` → `class`, `htmlFor` → `for`,
  `onClick` → `onclick` (all handlers lowercase), `style={{a: 1}}` → `style="a: 1px"` or
  `style:prop`, `dangerouslySetInnerHTML` → `{@html ...}`. Keep **every** Tailwind class string
  byte-identical, including template-literal conditionals (`class={`a ${x ? "b" : "c"}`}`).
- **Text:** copy every visible string exactly (case, punctuation, emoji, spacing).
- **Icons:** keep `<span class="material-symbols-outlined">name</span>` exactly.
- **State:** `useState(x)` → `let v = $state(x)`; setter calls → assignments (functional updaters
  `setX(prev => f(prev))` → `x = f(x)`). `useMemo`/derived values → `$derived` / `$derived.by`.
  `useRef` for DOM → `bind:this`; for mutable values → plain `let`.
- **Effects:** `useEffect(fn, [])` → `onMount(fn)` (return the cleanup). `useEffect` with deps →
  `$effect` reading exactly those deps (use `untrack` for everything else). Keep intervals,
  timeouts, `AbortController`s and cleanup identical.
- **Props:** same prop names and defaults as the React component (`let { variant = "primary",
  size = "md", ...rest } = $props()`). `children` → `{@render children?.()}`. Props that receive
  JSX (e.g. `footer`, `actions`, `icon` when it is an element) → snippet props with the **same
  name**. `...props` spread → `{...rest}`. `PropTypes` → drop (no runtime effect).
- **Lists:** `arr.map(x => <X key={k}/>)` → `{#each arr as x (k)}`. Conditionals `a && <X/>` /
  ternaries → `{#if}` / `{:else}`.
- **Context/hooks from Next:** `useRouter().push(u)` → `goto(u)`, `.replace(u)` →
  `goto(u, { replaceState: true })`, `.back()` → `history.back()`, `.refresh()` →
  `invalidateAll()`. `usePathname()` → `page.url.pathname` (`import { page } from "$app/state"`).
  `useSearchParams()` → `page.url.searchParams`. `useParams()` → `page.params`.
  `<Link href>` → `<a href>`. `next/image` `<Image>` → `<img>` with the same attributes.
  `next/dynamic(() => import(...), { ssr:false })` → `{#await import(...)}` or `onMount` import.
- **Server components:** pages that are `async` server components (e.g. dashboard `page.js` calling
  `getMachineId()`) must obtain the same data from the Rust backend through an existing
  reference API route. If no reference route exists, list it under `missingApi` in your report —
  do **not** invent an endpoint.
- **Zustand stores:** `import useXStore from "$lib/store/xStore"`. Read reactively with
  `$useXStore.field` (the shim implements the Svelte store contract); call actions with
  `useXStore.getState().action(...)`. Selector calls `useXStore((s) => s.a)` → `$useXStore.a`.
- **Third-party libraries:** `@dnd-kit/*` → `svelte-dnd-action` (vertical list reordering, same
  keyboard/pointer behaviour and the same reorder → API call); `@monaco-editor/react` →
  `monaco-editor` loaded in `onMount` with identical options; `@xyflow/react` → `@xyflow/svelte`
  with identical nodes/edges/options and `@xyflow/svelte/dist/style.css`.
- **TypeScript:** port as plain JavaScript inside `<script>` (no `lang="ts"`), mirroring the
  reference. Do not add types, validation, or extra error handling.
- **Files exporting several things** (one Svelte component per file):
  - extra named component exports → their own file in the same folder, named after the export
    (`Loading.js` → `Loading.svelte`, `Spinner.svelte`, `PageLoading.svelte`, `Skeleton.svelte`,
    `CardSkeleton.svelte`; `Modal.js` → `Modal.svelte`, `ConfirmModal.svelte`; `UsageStats.js` →
    `UsageStats.svelte`, `UsageStatsSkeleton.svelte`, `UsagePageSkeleton.svelte`;
    `ThemeProvider.js` → `ThemeProvider.svelte`). Inner, non-exported helper components of a
    page/component file become `<Parent><Inner>.svelte` next to it only when they render markup
    (e.g. `Sidebar.js`'s `ManualUpdatePanel` → `SidebarManualUpdatePanel.svelte`), or stay inline as
    `{#snippet}` when small.
  - compound members (`Card.Section`, `Card.Row`, `Card.ListItem`) → `CardSection.svelte`,
    `CardRow.svelte`, `CardListItem.svelte`; `src/lib/shared/components/index.js` attaches them
    (`Card.Section = CardSection`) so `<Card.Section>` markup stays identical.
  - non-component exports (hooks such as `useDialogBehavior` in `Modal.js`, helper functions,
    constants) → `<ExportName>.svelte.js` / `<file>.js` in the same folder with the same name.
- **Shared component barrel:** always import shared components from
  `$lib/shared/components` (the barrel), exactly as the reference imports
  `@/shared/components`; direct file imports are fine for components not in the barrel.

## 3. Shims (already in place)

- `zustand` / `zustand/middleware` → `src/lib/shims/zustand.js` (`create`, `persist`,
  `createJSONStorage`) returning a hook-callable store that also satisfies the Svelte store
  contract (`subscribe`, `getState`, `setState`).
- Node `os` (used only for platform strings in `open-sse/providers/shared.js`) →
  `src/lib/shims/os.js`.

## 4. CSS

`src/app.css` is the reference `globals.css` copied verbatim except:
`@import "tailwindcss" source("../../")` → `@import "tailwindcss";` and the Material Symbols
`url("./fonts/...")` → `url("$lib/fonts/...")`-equivalent relative path. Inter
(`next/font/google`, `--font-inter`) is provided by `@fontsource-variable/inter` and the
`--font-inter` variable on `<body>`.

## 5. What "done" means for a ported file

1. Every element, class, string, icon, handler, API call (URL, method, headers, body) and
   conditional in the reference file has a 1:1 counterpart.
2. Nothing exists in the Svelte file that is not in the reference file.
3. `npm --prefix web run check` reports no errors for your files.
4. Deviations forced by the framework are listed in your report with the reason.
