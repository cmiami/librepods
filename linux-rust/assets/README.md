# Asset provenance and release policy

All bundled application and device artwork was replaced on 2026-07-13 with
original geometric vector artwork created specifically for this fork. The
editable sources live in `source/`, carry `SPDX-License-Identifier:
AGPL-3.0-only`, and are distributed under the repository's
`AGPL-3.0-only` license. They contain no Apple logo or copied product render.

The PNGs consumed by Iced and desktop packaging are generated from those SVGs
with `scripts/render-assets.sh`. The script requires the pinned, pure-Rust
`resvg` 0.47.0 renderer, writes no timestamps, and is regenerated and compared
byte-for-byte in CI. Install it with
`cargo install --locked resvg --version 0.47.0`. The canonical window artwork
is:

- `airpods/airpods_buds.png`
- `airpods/airpods_case.png`
- `airpods/headphones.png`

`icon.png` is the generated 512 x 512 desktop/application icon. The tray icon
uses code-drawn geometry and does not embed separate artwork.

The previously embedded SF Pro and DejaVu Sans files were removed. LibrePods
uses Iced's normal font stack and no longer redistributes those font files.

To change an asset, edit its SVG source, run `just render-assets`, visually
inspect the PNG at its native resolution, and commit both source and output.
