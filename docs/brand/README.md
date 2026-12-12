# Wayline brand assets

The mark is a wayline: three streams of network traffic flowing toward an orange direction
arrow, with a green origin point. It is the DNS-derived view of where traffic is going.

## Files

| File | Use |
| --- | --- |
| `wayline-mark.svg` | The mark alone, 64×64. |
| `wayline-mark-512.png` | The mark at 512×512, transparent. |
| `wayline-logo.svg` | Horizontal logo for light backgrounds. |
| `wayline-logo-reversed.svg` | Horizontal logo for dark backgrounds. |
| `wayline-logo.png` | Horizontal logo at 720×192, transparent. |
| `wayline-banner-light.svg` / `.png` | README banner, light mode. |
| `wayline-banner-dark.svg` / `.png` | README banner, dark mode. |

## Palette

| Token | Hex | Use |
| --- | --- | --- |
| Navy | `#0B3A5B` | Backgrounds, wordmark on light. |
| Mist | `#E8EEF6` | Text on navy, light background. |
| Signal orange | `#E4572E` | The upper flag, the failing edge. |
| Route green | `#1F9D55` | The lower flag, a healthy edge. |

## Rules

- Keep clear space around the mark equal to the mark's height.
- Minimum width: 120 px for the horizontal logo, 24 px for the mark.
- Do not stretch, rotate, recolor, add shadows, or crop the mark.
- On navy, use the reversed logo or the banner's dark variant.
- The site, web UI, and favicon copies are kept in sync by `site/build.py`; this folder is the
  source for README and presentation assets.
