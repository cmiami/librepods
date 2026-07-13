#!/usr/bin/env python3
"""Generate Flatpak's offline crates.io sources from Cargo.lock.

This deliberately supports crates.io packages only. A future git or alternate
registry dependency must be reviewed and implemented explicitly instead of
silently producing a network-dependent Flatpak build.
"""

from __future__ import annotations

import argparse
import json
import tomllib
from pathlib import Path


CRATES_IO_SOURCES = {
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
}


def generate(lock_path: Path) -> list[dict[str, object]]:
    with lock_path.open("rb") as lock_file:
        lock = tomllib.load(lock_file)

    sources: list[dict[str, object]] = []
    for package in lock.get("package", []):
        source = package.get("source")
        if source is None:
            continue
        if source not in CRATES_IO_SOURCES:
            raise SystemExit(
                f"Unsupported Cargo source for {package['name']} {package['version']}: {source}"
            )

        name = package["name"]
        version = package["version"]
        checksum = package.get("checksum")
        if not checksum:
            raise SystemExit(f"Missing checksum for crates.io package {name} {version}")

        destination = f"cargo/vendor/{name}-{version}"
        sources.extend(
            [
                {
                    "type": "archive",
                    "archive-type": "tar-gzip",
                    "url": f"https://static.crates.io/crates/{name}/{name}-{version}.crate",
                    "sha256": checksum,
                    "dest": destination,
                },
                {
                    "type": "inline",
                    "contents": json.dumps({"package": checksum, "files": {}}),
                    "dest": destination,
                    "dest-filename": ".cargo-checksum.json",
                },
            ]
        )

    sources.append(
        {
            "type": "inline",
            "contents": (
                '[source.vendored-sources]\n'
                'directory = "cargo/vendor"\n\n'
                '[source.crates-io]\n'
                'replace-with = "vendored-sources"\n'
            ),
            "dest": "cargo",
            "dest-filename": "config.toml",
        }
    )
    return sources


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("lockfile", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()

    rendered = json.dumps(generate(args.lockfile), indent=4) + "\n"
    args.output.parent.mkdir(parents=True, exist_ok=True)
    temporary = args.output.with_suffix(args.output.suffix + ".tmp")
    temporary.write_text(rendered, encoding="utf-8")
    temporary.replace(args.output)


if __name__ == "__main__":
    main()
