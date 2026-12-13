# Codex Dream Skin integration

This directory vendors the Windows runtime from the sibling Codex Dream Skin
project under its MIT license. Quotio starts it only as part of a Codex app
launch profile and tears it down with that profile.

### Windows launch appearance

| Quotio setting | Profile | What runs |
| --- | --- | --- |
| 官方原生 / Native | `dream_skin_enabled: false` (default) | Standard Codex launcher, no skin runtime. |
| 官方增强 / Enhanced | enabled, `dream_skin_mode: "enhanced"` | Dream Skin wallpaper only. Uses the selected image and focus point; Codex owns fonts, colors, layout and light/dark mode. |
| 完整定制 / Full skin | enabled, `dream_skin_mode: "full"` or missing | Existing full CSS, theme tokens, custom controls and layout. |

Enhanced is a Quotio feature, not an OpenAI theme import. Both skin modes require
Store Codex and Node.js 22+ and use the same loopback debugging session. CLI
launches skip both. The wallpaper renderer does not load theme CSS, change the
root dark class or write Codex settings. Presets without an image share the
bundled background with different accent glows. Choose a different image via
Import image, save the profile, and restart that profile to apply it.

Local integration changes:

- no installer or shortcut creation is invoked;
- Quotio keeps sole ownership of temporary `~/.codex` backup and restore;
- the Windows celebrity/reference artwork is replaced with the upstream
  project's MIT-covered abstract `portal-hero.png` asset;
- renderer branding is neutralized to `Quotio Dream Skin`;
- Windows theme packs are loaded from `windows/themes/<id>`; the bundled
  presets include `dream`, `aurora`, `midnight`, plus the eight README
  gallery effects requested for the personal portable build;
- user-imported PNG, JPEG, and WebP images are converted into isolated theme
  packs under `%APPDATA%/Quotio/dream-skin/themes/<id>`; the original image
  stays outside the packaged application and is limited to 16 MB;
- Quotio dynamically merges bundled and user themes in the launch-profile
  selector, while Rust resolves and validates the final theme directory before
  passing it to PowerShell;
- atomic UTF-8 replacement uses a real same-directory backup path for
  PowerShell 5.1 and modern pwsh compatibility;
- the skin is packaged as a Quotio resource and requires Node.js 22 or newer
  on `PATH` at runtime.

The original project README is preserved as `README.upstream.md`. See
`UPSTREAM-SNAPSHOT.md` for source hashes and `LICENSE` / `NOTICE.md` for license
and trademark boundaries.

## Codex shell anchors (why `data-*`, not class names)

The injector has to find Codex's shell in a renderer it does not control. Codex
`26.730.8199.0` (Store auto-update, 2026-08-05) replaced the semantic class names
with hashed CSS-module classes — `main.main-surface` became
`main._MainContentSurface_<hash>` — which silently broke target discovery:
`connectCodexTargets` found no page matching the expected markers and every
Dream Skin launch failed at `--verify`, regardless of the selected theme.

That build also exposes stable semantic attributes, so anchors are matched on
those first and fall back to the old class names (both generations work):

| purpose        | preferred anchor                          | legacy fallback              |
| -------------- | ----------------------------------------- | ---------------------------- |
| shell main     | `main[data-app-shell-main-surface]`       | `main.main-surface`          |
| shell header   | `header[data-app-shell-application-menu-bar]` | `header.app-header-tint` |
| composer probe | `[data-codex-composer]`                   | `.composer-surface-chrome`   |
| composer chrome| `[data-composer-surface-variant]`         | `.composer-surface-chrome`   |
| sidebar        | `aside.app-shell-left-panel` (unchanged across both) |                   |

Never match a hashed CSS-module class (`_MainContentSurface_zbk1f_63`): the hash
changes on every Codex build. Also never fall back to a bare `document
.querySelector("main")` — on the new shell the first `<main>` is the outer window
frame, not the content surface, so layout math anchored to it is offset by the
sidebar width.

The verifier measures the renderer's marked hero, suggestions and composer.
For `pink-custom`, a collapsed heading or empty suggestion shell gets a
removable panel. Its buttons only prefill an empty native editor; they do not
submit. The editor and its toolbar stay native.

If that home layout still fails verification, the background launcher can retry
once in Enhanced mode on the same verified browser. It records the failed check
in `%LOCALAPPDATA%\CodexDreamSkin\verify-full.log`, checks the wallpaper separately
and reports the effective mode without editing the saved profile. Identity,
version or theme mismatches do not trigger this retry. Direct `--verify` remains
strict. With Playwright and Edge available, run
`node windows/tests/pink-home.test.mjs` to test both layouts offline.

## Colour tokens and semantic parts

A theme used to restyle Codex by naming Codex's own selectors, so the ten bundled
themes carry ~4300 lines of CSS between them and every Codex DOM change breaks
all of them at once. Themes can now declare data instead.

`theme.json` may carry three optional blocks. `renderer-inject.js` translates
them; nothing else in the theme is required.

| Field | Effect |
| --- | --- |
| `colors` | Each key becomes `--ds-theme-color-<key>` on `<html>`, in both camelCase and kebab-case (custom properties are case-sensitive and authors use both). Recognised keys: `background`, `panel`, `panelAlt`, `accent`, `accentAlt`, `secondary`, `highlight`, `text`, `muted`, `line`. |
| `appearance` | `"light"` / `"dark"` → `data-ds-appearance`, which drives `color-scheme`. |
| `art.focusX` / `art.focusY` | `--ds-art-focus-x` / `--ds-art-focus-y` (percentages), used as the wallpaper's `background-position`. |
| `art.taskMode` | `data-ds-task-mode`. `"ambient"` makes the base stylesheet cover the main surface with the theme image. |
| `art.safeArea` | `data-ds-safe-area`, for themes that want to keep one side clear. |

Declaring any colour also sets `data-ds-tokens` on `<html>`. The **token takeover
block at the end of `dream-skin.css`** is gated on that attribute and paints every
surface from the tokens. Themes that declare no colours never match it and render
exactly as before, which is what made migrating the existing themes safe.

Nine bundled themes are migrated: `aurora`, `midnight`, `clear-custom`,
`hatsune-miku`, `inspiration-cosmos`, `purple-night`, `red-white-scifi`,
`stage-black-gold`, `wealth-worker`. Their palettes came straight out of the
`--dream-ink / purple / violet / pink / blush / pearl / line` variables each of
them already defined, so the rendered colours are unchanged — verified per theme
by comparing the declared token against the computed style on each surface.
Between them they shed ~560 lines of CSS. Panels use a `panel -> panelAlt`
gradient rather than one flat fill, because these themes each had their own
per-surface gradient and a single flat colour visibly flattens them; deriving the
two stops from the theme's original gradient ends reproduces the old look.

Two are deliberately left alone:

- `dream` declares no palette because it *is* the base stylesheet's pink look;
  giving it tokens would change the default appearance, not preserve it.
- `pink-custom` is a full custom layout — of its 1583 lines the colour rules are a
  small fraction and the rest is calibrated geometry. Migrating it would mean
  deleting styling with nothing equivalent to take over, so its surfaces stay
  hand-written.

These nodes carry a `data-ds-part` attribute, so a theme can select them without
knowing anything about Codex's markup:

`root` (`<html>`), `shell` (main surface), `sidebar`, `menubar`, `home`, `hero`,
`card` (each suggestion button), `composer`, `editor`.

Two things to know before writing rules against them:

- The attributes are re-applied on every `ensure()` pass, because Codex swaps
  these nodes on re-render. Do not cache them.
- `[data-ds-part="x"]` alone is only specificity `(0,1,0)`, which loses to the
  base stylesheet's own rules. Prefer letting the token takeover block do the
  work; when a theme genuinely must override it, repeat the attribute
  (`[data-ds-part="hero"][data-ds-part][data-ds-part]`) rather than reaching for
  a Codex class name. The hero's base rule is a `:has()` chain at `(0,4,3)`, so
  it needs two repeats.

`themes/cecilylove002` is the worked example: a wallpaper theme whose entire
`theme.css` is one rule, because everything else is declared in `theme.json`.
