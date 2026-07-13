#!/usr/bin/env bash
set -euo pipefail

renderer="${RESVG:-$(command -v resvg || true)}"
if [[ ! -x "$renderer" ]]; then
    echo "resvg 0.47.0 is required (cargo install --locked resvg --version 0.47.0)" >&2
    exit 1
fi

renderer_version="$($renderer --version)"
if [[ "$renderer_version" != "0.47.0" ]]; then
    echo "Expected resvg 0.47.0, found $renderer_version" >&2
    exit 1
fi

render() {
    local source=$1
    local destination=$2
    # resvg is pure Rust and writes no timestamps, so the pinned renderer and
    # committed vector source produce byte-identical PNGs on every CI runner.
    "$renderer" --quiet --skip-system-fonts "$source" "$destination"
}

render assets/source/librepods-icon.svg assets/icon.png
render assets/source/earbuds.svg assets/airpods/airpods_buds.png
render assets/source/case.svg assets/airpods/airpods_case.png
render assets/source/headphones.svg assets/airpods/headphones.png

echo "Rendered original LibrePods artwork from assets/source"
