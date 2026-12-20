#!/usr/bin/env python3
"""Collect notices from the installed, locked wasm32 normal dependency tree.
Uses Python 3.11+ and cargo tree offline. No build or network access.
"""
import os
import subprocess
from collections import defaultdict
from pathlib import Path
import tomllib

ROOT = Path(__file__).resolve().parent.parent
CARGO_HOME = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
VENDOR = ROOT / "src-tauri/vendor"
NOTICE = ("licence", "license", "copying", "unlicense", "notice")
INVENTORY = defaultdict(list)


def package(name, version):
    directory = VENDOR / name
    if not (directory / "Cargo.toml").is_file():
        candidates = list((CARGO_HOME / "registry/src").glob("index.crates.io-*/" + name + "-" + version))
        if not candidates:
            raise SystemExit(f"Missing source for {name} {version}")
        directory = sorted(candidates)[0]
    meta = tomllib.loads((directory / "Cargo.toml").read_text(encoding="utf-8"))["package"]
    if meta["name"] != name or meta["version"] != version:
        raise SystemExit(f"Unexpected dependency version for {name}")
    return directory, meta


def main():
    manifest = ROOT / "browser/Cargo.toml"
    deps = subprocess.check_output([
        os.environ.get("CARGO", "cargo"), "tree", "--locked", "--offline",
        "--manifest-path", str(manifest), "--target", "wasm32-unknown-unknown",
        "--edges", "normal", "--no-dedupe", "--prefix", "none",
    ], text=True)
    print("Gardend browser RDF engine")
    print("Copyright Veronica Chambers (https://github.com/sophia-labs/gardend)")
    print((ROOT / "LICENSE").read_text(encoding="utf-8").strip())
    print("\nThird-party Rust packages")
    print("Includes build-time macros. Features in the native server can differ.")
    for line in sorted(set(deps.splitlines())):
        name, v, *_ = line.split()
        if name == "gardend-browser":
            continue
        version = v.removeprefix("v")
        directory, meta = package(name, version)
        files = [p for p in sorted(directory.iterdir()) if p.is_file() and p.name.lower().startswith(NOTICE)]
        if not files and meta.get("repository", "").startswith("https://github.com/oxigraph/oxigraph/"):
            files = sorted((VENDOR / "oxigraph").glob("LICENSE-*"))
        if not files or not meta.get("license"):
            raise SystemExit(f"Review license files for {name} {version}")
        print(f"{name} {version}   {meta['license']}   https://crates.io/crates/{name}/{version}")
        for path in files:
            text = path.read_text(encoding="utf-8").strip()
            if text:
                INVENTORY[text].append(f"{name} {version} ({path.name})")
    for text, users in INVENTORY.items():
        print("\n" + "=" * 64)
        print("\n".join(users))
        print("\n" + text)


if __name__ == "__main__":
    main()
