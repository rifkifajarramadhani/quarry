# Quarry brand guidelines

Quarry's visual identity follows the **Stratum** direction: Swiss/systems minimalism built on calibrated monochrome geometry and a single signal accent. Every design decision reinforces the product architecture—terraced quarried stone, chunked row storage, and crash-isolated precision.

## Mark and concept

The **Stratum** mark constructs a geometric **Q** from a square monolith divided by uniform 4 px horizontal strata seams and a 45° beveled extraction channel. The diagonal vermilion wedge forms both the tail of the **Q** and an extracted query slice.

- **Primary wordmark:** `Quarry` (without "DB"). Use **Quarry Database Client** only where a descriptive Marketplace or store title is required.
- **Clear space:** Maintain a minimum clear zone around the mark equal to **25% of the mark's width** on all sides (16 units on the 64×64 grid).
- **Minimum size:**
  - Full-color mark: `20 px` digital / `8 mm` print.
  - Pixel-snapped monochrome workbench mark (`extension/media/results.svg`): `16 px` digital.
  - Horizontal lockup: `110 px` wide digital.

## Asset inventory

| Asset | Path | Format / Size | Usage |
| --- | --- | --- | --- |
| Master mark (dark UI) | `assets/brand/quarry-mark-dark.svg` | SVG (`64×64`) | Dark surfaces, presentations, dark docs |
| Master mark (light UI) | `assets/brand/quarry-mark-light.svg` | SVG (`64×64`) | Light surfaces, print, light docs |
| Monochrome mark | `assets/brand/quarry-mark-mono.svg` | SVG (`64×64`, `currentColor`) | Watermarks, stamps, single-ink print |
| Horizontal lockup (dark) | `assets/brand/quarry-lockup-dark.svg` | SVG (outlined paths) | Dark-mode README, headers, banners |
| Horizontal lockup (light) | `assets/brand/quarry-lockup-light.svg` | SVG (outlined paths) | Light-mode README, headers, docs |
| App icon master | `assets/brand/quarry-icon.svg` | SVG (`512×512`) | Source vector for all raster app icons |
| Web / store icons | `assets/brand/icon-512.png`, `icon-192.png` | PNG (`512²`, `192²`) | Web manifests, release notes, listings |
| Favicon (vector) | `assets/brand/favicon.svg` | SVG (`32×32`) | Modern browsers (pinned Basalt tile) |
| Favicon (ICO) | `assets/brand/favicon.ico` | ICO (`16²`, `32²`, `48²`) | Legacy browsers and root `/favicon.ico` |
| Favicon (PNG) | `assets/brand/favicon-32x32.png` | PNG (`32×32`) | Standard PNG fallback |
| Apple touch icon | `assets/brand/apple-touch-icon.png` | PNG (`180×180`, opaque) | iOS/iPadOS home screen (no pre-rounding) |
| Social / Open Graph preview | `assets/brand/social-preview.png` | PNG (`1280×640`) | GitHub social preview, Open Graph / X cards |
| VS Code Marketplace icon | `extension/media/icon.png` | PNG (`256×256`) | `extension/package.json` `icon` (PNG required by `vsce`) |
| VS Code workbench icon | `extension/media/results.svg` | SVG (`16×16`, `currentColor`) | Quarry Activity Bar and Panel containers, pixel-snapped |

## Color system

90% of any layout should stay in calibrated Basalt and Limestone neutrals. Reserve Signal Vermilion strictly for primary brand emphasis, active state indicators, and key calls to action. All text/UI accent pairings clear **WCAG AA (≥ 4.5:1)**.

| Token | Role | HEX | RGB | Contrast |
| --- | --- | --- | --- | --- |
| Basalt Ink | Primary dark canvas & light-mode ink | `#0B0C0E` | `11, 12, 14` | `18.3:1` vs Limestone |
| Slate Tile | Elevated dark tile & icon backing | `#111317` | `17, 19, 23` | `17.3:1` vs Limestone |
| Slate Border | Dark hairline rules & tile border | `#242832` | `36, 40, 50` | Structural hairline |
| Quartz Muted | Secondary metadata & labels | `#8B919E` | `139, 145, 158` | `6.1:1` vs Basalt Ink |
| Limestone | Light canvas & dark-mode primary ink | `#F6F6F4` | `246, 246, 244` | `18.3:1` vs Basalt Ink |
| Limestone Rule | Light hairline rules | `#DCDCD8` | `220, 220, 216` | Structural hairline |
| Signal Vermilion | Primary accent on dark surfaces | `#E05A33` | `224, 90, 51` | `5.5:1` vs Basalt Ink |
| Deep Vermilion | Accessible accent on light surfaces | `#C94620` | `201, 70, 32` | `4.9:1` vs Limestone |

VS Code Marketplace `galleryBanner` uses `"color": "#0B0C0E"` with `"theme": "dark"`.

## Typography

Both typefaces are open-source under the **SIL Open Font License (OFL)**, matching Quarry's Apache-2.0 distribution with zero font-licensing restrictions. Lockup SVGs ship with outlined vector paths so they render identically across GitHub, VS Code, and browsers without local font installation.

- **Display / Wordmark / UI:** `Inter` (`SemiBold 600` for headings and lockups with `-0.03em` tracking; `Regular 400` / `Medium 500` for body copy).
  - Fallback stack: `'Inter', 'Helvetica Neue', system-ui, -apple-system, sans-serif`
- **Code / Technical metadata:** `JetBrains Mono` (`Regular 400` / `Bold 700`; uppercase micro-labels at `+0.06em` tracking).
  - Fallback stack: `'JetBrains Mono', ui-monospace, SFMono-Regular, monospace`

## Web favicon snippet

```html
<link rel="icon" href="/favicon.ico" sizes="48x48" />
<link rel="icon" href="/favicon.svg" type="image/svg+xml" />
<link rel="icon" href="/favicon-32x32.png" type="image/png" sizes="32x32" />
<link rel="apple-touch-icon" href="/apple-touch-icon.png" sizes="180x180" />
```

## Do's and don'ts

- **Do** pair `quarry-lockup-dark.svg` with dark backgrounds and `quarry-lockup-light.svg` with light backgrounds (use `<picture>` with `prefers-color-scheme` in Markdown/HTML).
- **Do** use `extension/media/results.svg` for 16 px VS Code UI chrome—it is optically snapped to a 1 px grid.
- **Don't** apply drop shadows, outer glows, gradients, or 3D bevels to the Stratum mark.
- **Don't** rotate, shear, or recolor the vermilion extraction wedge into engine-specific colors (e.g., PostgreSQL blue).
- **Don't** place the dark-mode vermilion (`#E05A33`) as small body text on light backgrounds; use Deep Vermilion (`#C94620`).
- **Don't** pre-round `apple-touch-icon.png`; keep it full-bleed square so iOS applies its native mask cleanly.
