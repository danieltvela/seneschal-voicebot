# Seneschal — Brand & Logo Guide

Visual identity for **Seneschal**, a mono-user voice AI assistant.
The name **Seneschal** comes from the historic office of steward: a trusted
administrator who manages a household on behalf of its owner. In this project,
**the user is the sovereign** and the assistant serves. The mark is a **plain
white standard with no shield or emblem**, expressing that restraint.

Seneschal is an independent open-source project. It is not affiliated with or
endorsed by any entertainment franchise. Brand provenance and legal-notice
details live in [`LICENSE-SENESCHAL.md`](LICENSE-SENESCHAL.md) and the brand
research record in [`doc/BRANDING.md`](doc/BRANDING.md).

## Logo files

| File | Purpose |
|------|---------|
| `assets/logo.svg` | Primary horizontal lockup — icon + wordmark. |
| `assets/logo-icon.svg` | Icon only (banner mark) — favicon, avatars, app stores. |
| `assets/logo-wordmark.svg` | Wordmark only — footers, headers, documents. |
| `assets/concepts/seneschal_mark_stars_banner_v1.svg` | Earlier concept study (three stars over standard); kept for reference only. |

## The mark

The icon is a **plain white banner** hung from a bar, with a swallowtail lower
edge and **no emblem**. It deliberately avoids crowns, shields, or crests: the
mark represents service and stewardship, not sovereignty.

## Color

The artwork uses `currentColor`, so it themes automatically.

| Token | Hex | Use |
|-------|-----|-----|
| `--banner` | `#FFFFFF` | Banner fill on **dark** fields (primary). |
| `--ink` | `#0B1220` | Banner fill on **light** fields. |
| `--field` | `#0B1220` | Preferred dark background. |
| `--field-2` | `#141C2E` | Dark field gradient stop. |
| `--silver` | `#9AA8BD` | Accent / edge lines. |

**How to theme:** set the SVG `color` property —
`color:#FFFFFF` on dark backgrounds, `color:#0B1220` on light backgrounds.

Keep to **one** foreground color plus the background; no extra palette.

## Typography (wordmark)

- Family: **Inter** (preferred), fallback `Work Sans`, `Segoe UI`,
  `Helvetica Neue`, Arial, sans-serif.
- Weight: 600. Letter-spacing: +1px.
- The wordmark is set in `currentColor` and follows the same theming as the
  icon.

## Clear space & minimum size

- **Clear space:** keep a margin around the lockup equal to the height of the
  banner icon (the square at the left). Nothing else should enter this zone.
- **Minimum size:** the icon must remain legible at **16×16 px** (favicon).
  Do not set the wordmark below ~18px tall in practice.

## Usage rules

**Do:**
- Keep the banner proportion intact (don't stretch/squash).
- Recolor only via `currentColor` (white on dark, ink on light).
- Maintain clear space.

**Don't:**
- Add crowns, shields, or any emblem to the banner (defeats the concept).
- Apply drop shadows, glows, or gradients to the mark.
- Rotate, skew, or outline the banner.
- Reorder icon/wordmark or change the gap arbitrarily.

## Licensing and brand decisions

Decisions recorded under issue #61 (see [`doc/BRANDING.md`](doc/BRANDING.md)):

- **Logo artwork:** released under **CC BY 4.0** (attribution: Seneschal
  project). Because CC BY 4.0 permits commercial reuse with attribution, the
  existing SVG artwork is **not** treated as an exclusive commercial brand
  asset. We will not claim exclusive rights in the published artwork.
- **Name and wordmark:** the Seneschal name/wordmark is the project identity;
  third parties should not use it as the name of a competing product. No
  trademark registration or legal clearance is claimed by this repository.
- **Future commercial packaging:** if a commercial product needs an exclusive
  visual identity, commission a distinct app-store icon/wordmark and obtain
  formal trademark clearance before release. Do not rely on the CC BY 4.0 mark
  as a reserved commercial logo.
- **Typeface:** Inter is licensed under the **SIL Open Font License (OFL)**.
- The project code retains its own separate license in
  [`LICENSE-SENESCHAL.md`](LICENSE-SENESCHAL.md).
- **App Store / iOS metadata:** no upload should occur before the `seneschal`
  bundle-ID, target, permission-string and metadata review is complete.

## Generating raster exports

```bash
# favicon / social PNGs from the icon (requires resvg or rsvg-convert + icotool)
rsvg-convert -w 1024 -h 1024 assets/logo-icon.svg -o logo-icon-1024.png
rsvg-convert -w 512  -h 128  assets/logo.svg        -o logo-660x160.png
# optimize
svgo assets/logo.svg assets/logo-icon.svg assets/logo-wordmark.svg
```
