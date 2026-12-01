#!/usr/bin/env bash
# stage-app.sh: lay out what Sophia carries where the Tauri bundler takes it from, on macOS, Linux or Windows (Git
# Bash), from parts already built. The app release workflow (.github/workflows/app-release.yml) runs it; build-app.sh
# is the same on a Mac from checkouts, with the Node.js and pdfium that Mac has.
#
#   shell/stage-app.sh --target <rust triple> --gardend <bin> --ui <dir> --vehicle <service dir> \
#                      --choreograph <service dir> [--node <node binary>] [--pdfium <library>] [--build-info <file>]
#
# --ui is Shrubbery's dist-selfhost; --vehicle and --choreograph are built service folders (vehicle's
# ts/scripts/build-service.mjs, Choreograph's deploy/build-gardend-service.mjs with this target's libSQL binding).
# Without --node or --pdfium it downloads the official Node.js and the pdfium-binaries build pinned below for the
# target and checks each against its sha256.
#
# What it writes (under shell/src-tauri):
#   binaries/gardend-<triple>[.exe]   the engine, as Tauri's externalBin wants it
#   stage/ui/  stage/services/{vehicle,choreograph}/  stage/node/bin/node[.exe] (+ LICENSE)
#   stage/lib/<libpdfium.dylib | libpdfium.so | pdfium.dll> (+ LICENSE.pdfium)
#   stage/BUILD.txt                   what went in (pass --build-info to add lines to it)
set -euo pipefail

# Node.js: an official build, self-contained (https://nodejs.org/dist/v$NODE_VERSION/SHASUMS256.txt).
NODE_VERSION=22.23.5
node_asset() {
  case $1 in
    aarch64-apple-darwin) echo "node-v$NODE_VERSION-darwin-arm64.tar.gz e7131995759b61a0170b646010d2ad35a5d37b4cb0d471f3e8317eac6f742f3d" ;;
    x86_64-apple-darwin) echo "node-v$NODE_VERSION-darwin-x64.tar.gz c53383238206b9ae4db23c5d8a63645e2e753bec8ab51a49cc81939aa64e9422" ;;
    x86_64-unknown-linux-gnu) echo "node-v$NODE_VERSION-linux-x64.tar.gz c54118104acc524633b5abe106bbf44a53126ec8b4e5fa105cb92b5d7de8a1a1" ;;
    aarch64-unknown-linux-gnu) echo "node-v$NODE_VERSION-linux-arm64.tar.gz 8bd3dc69eee8f3f226315a80d7d1d4faccf217a4c8fae500168ac2e38f3bdba3" ;;
    x86_64-pc-windows-msvc) echo "node-v$NODE_VERSION-win-x64.zip 4a191082e9706866830379d577d2cc8a50c776fcd9436a8d061b063ed0d9a0e3" ;;
    *) return 1 ;;
  esac
}

# pdfium: bblanchon/pdfium-binaries at the version pdfium-render's `pdfium_latest` binds (pdfium-render 0.9.4: 7881).
PDFIUM_RELEASE=chromium/7881
pdfium_asset() {
  case $1 in
    aarch64-apple-darwin) echo "pdfium-mac-arm64.tgz 52e94ca5aa8847934330daf3f8150c190682c5ca93831468794f8b90d4392e40 lib/libpdfium.dylib" ;;
    x86_64-apple-darwin) echo "pdfium-mac-x64.tgz 6dedf83990e0e3d6b7c93c9e7589c5a126b0ae14b7464d76120cff7a26afb18b lib/libpdfium.dylib" ;;
    x86_64-unknown-linux-gnu) echo "pdfium-linux-x64.tgz 1470e21b8b4a3b4ad7f85684e2da11d94f3b69a86d81dee11b9b6709d927ac1d lib/libpdfium.so" ;;
    aarch64-unknown-linux-gnu) echo "pdfium-linux-arm64.tgz ee7f7b7d5468958336a818c1cd580bdd20972846b7377b13f9a923d92d1d4674 lib/libpdfium.so" ;;
    x86_64-pc-windows-msvc) echo "pdfium-win-x64.tgz 73cc0de638ac2095e7445bf56a38200a5b7c7ca0e9f4ba144598f2457377ac08 bin/pdfium.dll" ;;
    *) return 1 ;;
  esac
}

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
TAURI=$HERE/src-tauri
STAGE=$TAURI/stage

say() { printf 'stage-app: %s\n' "$*" >&2; }
die() { say "$*"; exit 1; }
sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

TARGET= GARDEND= UI= VEHICLE= CHOREOGRAPH= NODE= PDFIUM= BUILD_INFO=
while (($#)); do
  case $1 in
    --target) TARGET=$2; shift 2 ;;
    --gardend) GARDEND=$2; shift 2 ;;
    --ui) UI=$2; shift 2 ;;
    --vehicle) VEHICLE=$2; shift 2 ;;
    --choreograph) CHOREOGRAPH=$2; shift 2 ;;
    --node) NODE=$2; shift 2 ;;
    --pdfium) PDFIUM=$2; shift 2 ;;
    --build-info) BUILD_INFO=$2; shift 2 ;;
    -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

[[ -n $TARGET ]] || die "--target <rust triple> is required"
node_asset "$TARGET" >/dev/null || die "no pinned Node.js for $TARGET"
EXE=; [[ $TARGET == *windows* ]] && EXE=.exe
[[ -f $GARDEND ]] || die "--gardend must be the gardend binary"
[[ -f $UI/index.html ]] || die "--ui must be Shrubbery's dist-selfhost (no index.html in ${UI:-?})"
[[ -f $VEHICLE/service.json && -f $VEHICLE/app/main.mjs ]] || die "--vehicle must be a built vehicle service folder"
[[ -f $CHOREOGRAPH/service.json && -f $CHOREOGRAPH/app/main.mjs ]] || die "--choreograph must be a built Choreograph service folder"
ls "$CHOREOGRAPH"/app/node_modules/@libsql/*/index.node >/dev/null 2>&1 || die "--choreograph carries no libSQL binding"

WORK=$(mktemp -d "${TMPDIR:-/tmp}/stage-app-XXXXXX")
trap 'rm -rf "$WORK"' EXIT

fetch() { # <url> <sha256> <into>
  say "fetching $1"
  curl -fsSL --retry 3 -o "$3" "$1"
  local got; got=$(sha256 "$3")
  [[ $got == "$2" ]] || die "sha256 of $1 is $got, not the pinned $2"
}

unpack() { # <archive> <into>
  mkdir -p "$2"
  case $1 in
    *.zip) if command -v unzip >/dev/null; then unzip -q "$1" -d "$2"
           else powershell -NoProfile -Command "Expand-Archive -LiteralPath '$(cygpath -w "$1")' -DestinationPath '$(cygpath -w "$2")'"; fi ;;
    *) tar -xzf "$1" -C "$2" ;;
  esac
}

mkdir -p "$TAURI/binaries"
rm -f "$TAURI"/binaries/gardend-*
install -m 755 "$GARDEND" "$TAURI/binaries/gardend-$TARGET$EXE"
rm -rf "$STAGE" && mkdir -p "$STAGE/services" "$STAGE/node/bin" "$STAGE/lib"
cp -R "$UI" "$STAGE/ui"
cp -R "$VEHICLE" "$STAGE/services/vehicle"
cp -R "$CHOREOGRAPH" "$STAGE/services/choreograph"

if [[ -n $NODE ]]; then
  cp "$NODE" "$STAGE/node/bin/node$EXE"
else
  read -r name sum < <(node_asset "$TARGET")
  fetch "https://nodejs.org/dist/v$NODE_VERSION/$name" "$sum" "$WORK/$name"
  unpack "$WORK/$name" "$WORK/node"
  dir=$(echo "$WORK"/node/node-v*)
  if [[ -n $EXE ]]; then cp "$dir/node.exe" "$STAGE/node/bin/node.exe"; else cp "$dir/bin/node" "$STAGE/node/bin/node"; fi
  cp "$dir/LICENSE" "$STAGE/node/LICENSE"
fi
chmod 755 "$STAGE/node/bin/node$EXE"

lib_name=$(read -r _ _ inner < <(pdfium_asset "$TARGET"); basename "$inner")
if [[ -n $PDFIUM ]]; then
  cp "$PDFIUM" "$STAGE/lib/$lib_name"
else
  read -r name sum inner < <(pdfium_asset "$TARGET")
  fetch "https://github.com/bblanchon/pdfium-binaries/releases/download/$PDFIUM_RELEASE/$name" "$sum" "$WORK/$name"
  unpack "$WORK/$name" "$WORK/pdfium"
  cp "$WORK/pdfium/$inner" "$STAGE/lib/$lib_name"
  cp "$WORK/pdfium/LICENSE" "$STAGE/lib/LICENSE.pdfium"
fi

# The bundler clears extended attributes on every file, so every file must be writable.
chmod -R u+w "$STAGE"

node_version=$("$STAGE/node/bin/node$EXE" -v 2>/dev/null || echo "v$NODE_VERSION (not runnable here)")
{
  echo "built $(date -u +%Y-%m-%dT%H:%M:%SZ) for $TARGET"
  echo "gardend $("$GARDEND" --version 2>/dev/null | head -1 || echo '(not runnable here)')"
  [[ -f $VEHICLE/BUILD.json ]] && echo "vehicle $(sed -n 's/.*"vehicleCommit": *"\([0-9a-f]*\)".*/\1/p' "$VEHICLE/BUILD.json" | cut -c1-12)"
  [[ -f $CHOREOGRAPH/BUILD.json ]] && echo "choreograph $(sed -n 's/.*"choreographCommit": *"\([0-9a-f]*\)".*/\1/p' "$CHOREOGRAPH/BUILD.json" | cut -c1-12) (libSQL $(ls "$CHOREOGRAPH/app/node_modules/@libsql" | tr '\n' ' ' | sed 's/ $//'))"
  echo "node $node_version"
  if [[ -n $PDFIUM ]]; then echo "pdfium $PDFIUM"; else echo "pdfium $PDFIUM_RELEASE (bblanchon/pdfium-binaries)"; fi
  [[ -n $BUILD_INFO ]] && cat "$BUILD_INFO"
} >"$STAGE/BUILD.txt"
cat "$STAGE/BUILD.txt" >&2
say "staged for $TARGET in $STAGE"
