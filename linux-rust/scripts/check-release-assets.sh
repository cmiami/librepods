#!/usr/bin/env bash
set -euo pipefail

if [[ ! -x packaging/AppRun ]]; then
    echo "packaging/AppRun must be committed as executable" >&2
    exit 1
fi

required_airpods_assets=(
    assets/airpods/airpods_buds.png
    assets/airpods/airpods_case.png
    assets/airpods/headphones.png
)

for asset in "${required_airpods_assets[@]}" assets/icon.png; do
    if [[ ! -f "$asset" ]]; then
        echo "Missing release asset: $asset" >&2
        exit 1
    fi
done

mapfile -t airpods_assets < <(find assets/airpods -maxdepth 1 -type f -name '*.png' -print | sort)
if [[ ${#airpods_assets[@]} -ne ${#required_airpods_assets[@]} ]]; then
    echo "Expected exactly the three canonical device window assets" >&2
    printf 'Found: %s\n' "${airpods_assets[*]}" >&2
    exit 1
fi

for source in assets/source/librepods-icon.svg assets/source/earbuds.svg \
    assets/source/case.svg assets/source/headphones.svg; do
    if [[ ! -f "$source" ]] || ! grep -q 'SPDX-License-Identifier: AGPL-3.0-only' "$source"; then
        echo "Missing or unlicensed vector source: $source" >&2
        exit 1
    fi
done

if find assets -type f \( -name '*.otf' -o -name '*.ttf' \) -print -quit | grep -q .; then
    echo "Bundled font files are not allowed without documented provenance" >&2
    exit 1
fi

python3 - <<'PY'
from pathlib import Path
from struct import unpack


def png_dimensions(path: Path) -> tuple[int, int]:
    data = path.read_bytes()[:24]
    if len(data) != 24 or data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        raise SystemExit(f"{path} is not a valid PNG")
    return unpack(">II", data[16:24])


icon = Path("assets/icon.png")
if png_dimensions(icon) != (512, 512):
    raise SystemExit(f"{icon} must be exactly 512 x 512 pixels")

for asset in sorted(Path("assets/airpods").glob("*.png")):
    if png_dimensions(asset) != (1024, 1024):
        raise SystemExit(f"{asset} must be exactly 1024 x 1024 pixels")
PY
