#!/bin/sh
# Zips the Chromium browser extension for the Chrome Web Store / unpacked testing:
#   dist/sdm-chromium.zip
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
ver=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$root/Cargo.toml" | head -n1)
ext="$root/extension"
out="$root/dist"
mkdir -p "$out"
stage=$(mktemp -d)
cp "$ext/common.js" "$ext/content.js" "$ext/hook.js" "$ext/background.js" "$ext/popup.html" "$ext/popup.js" "$stage/"
cp -r "$ext/icons" "$stage/icons"
python3 - "$ext/manifest.chromium.json" "$stage/manifest.json" "$ver" << 'PY'
import json, sys
src, dst, ver = sys.argv[1:4]
with open(src, "r", encoding="utf-8") as f:
    manifest = json.load(f)
manifest["version"] = ver
# Chrome Web Store assigns/manages the store key and rejects uploads containing "key".
manifest.pop("key", None)
with open(dst, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
PY
rm -f "$out/sdm-chromium.zip"
( cd "$stage" && zip -qr "$out/sdm-chromium.zip" . -x "*/.DS_Store" )
rm -rf "$stage"
echo "Wrote $out/sdm-chromium.zip"
